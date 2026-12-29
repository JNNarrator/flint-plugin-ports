//! 端口与进程: who owns a listening port, and what is eating the CPU.
//!
//! Two host capabilities do the work:
//!
//! - `shell.exec` runs `lsof` + `ps` (macOS) or `netstat` + `tasklist`
//!   (Windows). Both are read-only queries; the host shows one permission
//!   prompt for the capability, and "always allow" makes it permanent.
//! - `process.kill` stops a process after a second click on the same row.
//! - `process.set_priority` lowers a process (`below`) and the same action puts
//!   it back to `normal`.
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

use std::collections::{BTreeMap, HashMap, HashSet};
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
    ppid: u32,
    cpu: f32,
    mem_kb: u64,
    cmd: String,
}

/// One launchd job. macOS starts services from launchd, so killing a service
/// process just makes launchd start it again; stopping the *job* is the
/// operation the user wants. `brew` is the `brew services` name when the
/// label is `homebrew.mxcl.<name>`.
#[derive(Debug, Clone, PartialEq)]
struct Service {
    label: String,
    pid: Option<u32>,
    brew: Option<String>,
    /// `brew services list` status (`started` / `stopped` / `none`).
    brew_status: Option<String>,
}

impl Service {
    fn name(&self) -> &str {
        self.brew.as_deref().unwrap_or(&self.label)
    }

    fn running(&self) -> bool {
        self.pid.is_some() || self.brew_status.as_deref() == Some("started")
    }
}

#[derive(Debug, Default)]
struct Snapshot {
    ports: Vec<Port>,
    procs: Vec<Proc>,
    services: Vec<Service>,
    /// The brew executable that answered `brew services list`, reused for
    /// service actions.
    brew_program: Option<String>,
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
    Services,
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
    /// The current user's uid, read once and reused for `launchctl gui/<uid>`.
    uid: Option<String>,
    /// Services this session stopped with `launchctl bootout`. Bootout removes
    /// a non-brew job from `launchctl list` entirely, and a row that vanishes
    /// cannot be started again from here; keeping it in the list as 已停止 is
    /// what makes stop/start a round trip.
    remembered: Vec<Service>,
    /// Pids this session lowered to `below` with the 降低优先级 action, so the
    /// same action can put them back to `normal` (we do not read the current
    /// priority back from the OS).
    lowered: HashSet<u32>,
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
        _reader: &mut impl Read,
        _writer: &mut impl Write,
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
            // Do not scan here: `open_window` has a three second budget, and
            // lsof + ps + launchctl + brew services can exceed it on a busy
            // machine - the host would then have no window to show. The last
            // snapshot stays on screen; 刷新 fetches a new one.
            self.status = Some("数据可能已过期，点「刷新」更新".to_string());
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
            (Some(id), "stop_service") => self.service_action(reader, writer, id, "stop"),
            (Some(id), "start_service") => self.service_action(reader, writer, id, "start"),
            (Some(id), "restart_service") => self.service_action(reader, writer, id, "restart"),
            (Some(id), "kill") => self.kill_row(reader, writer, id),
            (Some(id), "priority") => self.toggle_priority(reader, writer, id),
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
                // A port number typed in the port tab would leave the 服务
                // tab looking empty; each tab starts with a clean filter.
                self.query.clear();
                self.mode = match other {
                    "filter:procs" => Mode::Processes,
                    "filter:services" => Mode::Services,
                    _ => Mode::Ports,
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
            Ok(mut snapshot) => {
                // Keep the services this session stopped visible: bootout
                // removed them from launchctl's list. If one is in the fresh
                // list again (started elsewhere), forget the remembered copy.
                self.remembered.retain(|service| {
                    !snapshot
                        .services
                        .iter()
                        .any(|fresh| fresh.label == service.label)
                });
                for service in &self.remembered {
                    snapshot.services.push(service.clone());
                }
                snapshot
                    .services
                    .sort_by_key(|service| service.name().to_lowercase());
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
        // A 服务 row copies its name; a port/process row copies its address
        // or command line below.
        if let Some(name) = self
            .service_row_for_id(id)
            .map(|service| service.name().to_string())
        {
            match ask_host(reader, writer, "clipboard.write", json!({ "text": name })) {
                Ok(_) => self.status = Some(format!("已复制：{name}")),
                Err(error) => self.status = Some(format!("复制失败：{error}")),
            }
            return;
        }
        let (pid, port) = decode_id(id);
        let text = match port {
            Some(port) => copy_addr(&self.snapshot.ports, pid, port),
            None => self.command_line(reader, writer, pid),
        };
        if text.is_empty() {
            self.status = Some("这一行已经没有数据了，点「刷新」重读".to_string());
            return;
        }
        match ask_host(reader, writer, "clipboard.write", json!({ "text": text })) {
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
    fn command_line(&self, reader: &mut impl Read, writer: &mut impl Write, pid: u32) -> String {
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
            self.status = Some(format!("再点一次「结束」确认结束 {name}（PID {pid}）"));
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

    /// 降低 / 恢复正常优先级. `process.set_priority` is a medium-risk capability
    /// granted at install, so there is no per-call prompt. We remember which
    /// pids we lowered this session (the OS priority is not read back), so the
    /// same action can put them back to normal.
    fn toggle_priority(&mut self, reader: &mut impl Read, writer: &mut impl Write, id: u64) {
        let (pid, port) = decode_id(id);
        if pid <= 1 {
            self.status = Some("这个进程不能调整优先级".to_string());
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
        let lowered = self.lowered.contains(&pid);
        let (level, restore) = if lowered {
            ("normal", true)
        } else {
            ("below", false)
        };
        match ask_host(
            reader,
            writer,
            "process.set_priority",
            json!({ "pid": pid, "level": level }),
        ) {
            Ok(_) => {
                if restore {
                    self.lowered.remove(&pid);
                } else {
                    self.lowered.insert(pid);
                }
                self.status = Some(if restore {
                    format!("已恢复优先级：{name}（PID {pid}）")
                } else {
                    format!("已降低优先级：{name}（PID {pid}）")
                });
            }
            Err(error) => self.status = Some(format!("设置优先级失败：{error}")),
        }
    }

    /// The service that owns a process. launchd tracks the job's own pid, but
    /// a formula may start a wrapper (`mysqld_safe`) that forks the real
    /// daemon, so a pid match alone misses the process listening on the port.
    /// Walking up the parent chain covers both.
    fn service_for_pid(&self, pid: u32) -> Option<&Service> {
        let mut current = Some(pid);
        for _ in 0..6 {
            let pid = current?;
            if let Some(service) = self
                .snapshot
                .services
                .iter()
                .find(|service| service.pid == Some(pid))
            {
                return Some(service);
            }
            current = self
                .snapshot
                .procs
                .iter()
                .find(|proc| proc.pid == pid)
                .map(|proc| proc.ppid);
        }
        None
    }

    /// A row in the 服务 list, by its hashed id. Kept separate from
    /// [`Self::service_for_item`] so a port row's primary "copy address"
    /// cannot accidentally copy a service name.
    fn service_row_for_id(&self, id: u64) -> Option<&Service> {
        self.snapshot
            .services
            .iter()
            .find(|service| service_row_id(&service.label) == id)
    }

    fn service_for_item(&self, id: u64) -> Option<&Service> {
        self.service_row_for_id(id).or_else(|| {
            let (pid, _) = decode_id(id);
            self.service_for_pid(pid)
        })
    }

    /// The current user's uid, read once. `launchctl` wants `gui/<uid>/<label>`
    /// and there is no way to spell "this user" without it.
    fn uid(&mut self, reader: &mut impl Read, writer: &mut impl Write) -> Result<String, String> {
        if let Some(uid) = &self.uid {
            return Ok(uid.clone());
        }
        let output = shell(reader, writer, "/usr/bin/id", &["-u"])?;
        let uid = output.trim().to_string();
        if uid.is_empty() {
            return Err("读不到当前用户 id".to_string());
        }
        self.uid = Some(uid.clone());
        Ok(uid)
    }

    /// Stop / start / restart a launchd job. Brew-managed services go through
    /// `brew services`, which knows where the plist is and does the bootout
    /// itself; everything else uses launchctl in the user's GUI domain.
    fn service_action(
        &mut self,
        reader: &mut impl Read,
        writer: &mut impl Write,
        id: u64,
        action: &str,
    ) {
        let Some(service) = self.service_for_item(id).cloned() else {
            self.status = Some("找不到这个服务，点「刷新」".to_string());
            return;
        };
        let result = match service.brew.as_deref() {
            Some(name) => {
                let program = self
                    .snapshot
                    .brew_program
                    .clone()
                    .unwrap_or_else(|| "/opt/homebrew/bin/brew".to_string());
                let verb = match action {
                    "stop" => "stop",
                    "start" => "start",
                    _ => "restart",
                };
                shell_lenient(reader, writer, &program, &["services", verb, name]).map(|_| {
                    format!(
                        "已{}服务：{name}",
                        match action {
                            "stop" => "停止",
                            "start" => "启动",
                            _ => "重启",
                        }
                    )
                })
            }
            None => {
                let uid = match self.uid(reader, writer) {
                    Ok(uid) => uid,
                    Err(error) => {
                        self.status = Some(format!("服务操作失败：{error}"));
                        return;
                    }
                };
                let domain = format!("gui/{uid}");
                let target = format!("{domain}/{}", service.label);
                match action {
                    "stop" => {
                        shell_lenient(reader, writer, "/bin/launchctl", &["bootout", &target])
                            .map(|_| format!("已停止服务：{}", service.name()))
                    }
                    "start" => {
                        // A job that is loaded but stopped starts with
                        // `kickstart`; one that was booted out needs its plist
                        // back. Try both, in that order.
                        let home = std::env::var("HOME").unwrap_or_default();
                        let plist = format!("{home}/Library/LaunchAgents/{}.plist", service.label);
                        shell_lenient(
                            reader,
                            writer,
                            "/bin/launchctl",
                            &["bootstrap", &domain, &plist],
                        )
                        .or_else(|_| {
                            shell_lenient(reader, writer, "/bin/launchctl", &["kickstart", &target])
                        })
                        .map(|_| format!("已启动服务：{}", service.name()))
                    }
                    _ => shell_lenient(
                        reader,
                        writer,
                        "/bin/launchctl",
                        &["kickstart", "-k", &target],
                    )
                    .map(|_| format!("已重启服务：{}", service.name())),
                }
            }
        };
        match result {
            Ok(message) => {
                if action == "stop" {
                    if !self.remembered.iter().any(|s| s.label == service.label) {
                        self.remembered.push(Service {
                            label: service.label.clone(),
                            pid: None,
                            brew: service.brew.clone(),
                            brew_status: None,
                        });
                    }
                } else {
                    self.remembered.retain(|s| s.label != service.label);
                }
                self.rescan(reader, writer);
                self.status = Some(message);
            }
            Err(error) => {
                // The service may be half-changed; show the machine as it is.
                self.rescan(reader, writer);
                self.status = Some(format!("服务操作失败：{error}"));
            }
        }
    }

    /// Every launchd job in the user's domain (Apple's own excluded), running
    /// or stopped. This is the list that answers "stop it and keep it
    /// stopped".
    fn service_rows(&self, needle: &str) -> Vec<ServiceRow> {
        let mut rows: Vec<ServiceRow> = self
            .snapshot
            .services
            .iter()
            .map(|service| ServiceRow {
                label: service.label.clone(),
                name: service.name().to_string(),
                pid: service.pid,
                running: service.running(),
            })
            .filter(|row| row.matches(needle))
            .collect();
        rows.sort_by(|a, b| {
            b.running
                .cmp(&a.running)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        rows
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
        #[cfg(target_os = "macos")]
        let all_services = self.service_rows("");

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
                .map(|row| {
                    let lowered = self.lowered.contains(&row.pid);
                    proc_item(row, lowered)
                })
                .collect(),
            Mode::Services => self
                .service_rows(&needle)
                .into_iter()
                .take(100)
                .map(service_item)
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

        let mut filters = vec![
            json!({
                "id": "filter:ports",
                "label": "监听端口",
                "selected": self.mode == Mode::Ports,
                "count": all_ports.len()
            }),
            json!({
                "id": "filter:procs",
                "label": "进程",
                "selected": self.mode == Mode::Processes,
                "count": all_procs.len()
            }),
        ];
        // Service management is launchd-specific; the list is empty on
        // Windows, so the filter would only be a dead tab there.
        #[cfg(target_os = "macos")]
        filters.push(json!({
            "id": "filter:services",
            "label": "服务",
            "selected": self.mode == Mode::Services,
            "count": all_services.len()
        }));

        json!({
            "List": {
                "items": items,
                "filters": filters,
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
                    service: None,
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
                row.service = self
                    .service_for_pid(row.pid)
                    .map(|service| service.name().to_string());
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
                service: self
                    .service_for_pid(proc.pid)
                    .map(|service| service.name().to_string()),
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
    /// The launchd service this process belongs to, when there is one. A
    /// service process is killed and restarted by launchd, so its row offers
    /// stop/restart instead of a plain kill.
    service: Option<String>,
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
    service: Option<String>,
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
    let service = row.service.is_some();
    let subtitle = if service {
        format!("PID {} · 服务", row.pid)
    } else {
        format!("PID {}", row.pid)
    };
    let mut actions = vec![
        json!({ "id": "copy", "title": "复制地址", "kind": "custom", "primary": true }),
        json!({ "id": "copy", "title": "复制", "kind": "custom", "primary": false }),
        json!({ "id": "reveal", "title": "定位", "kind": "custom", "primary": false }),
    ];
    // A service process comes back when killed; the only useful verbs are
    // stop and restart of the job.
    if service {
        actions.push(
            json!({ "id": "stop_service", "title": "停止", "kind": "custom", "primary": false }),
        );
        actions.push(
            json!({ "id": "restart_service", "title": "重启", "kind": "custom", "primary": false }),
        );
    } else {
        actions.push(json!({ "id": "kill", "title": "结束", "kind": "custom", "primary": false }));
    }
    json!({
        "id": row_id(row.pid, Some(row.port)),
        "title": title,
        "caption": format!(":{}", row.port),
        "subtitle": subtitle,
        "icon": { "kind": "symbol", "name": "network" },
        "actions": actions,
        "source": PLUGIN_ID
    })
}

fn proc_item(row: ProcRow, lowered: bool) -> Value {
    let load = if row.cpu > 0.0 {
        format!("{:.1}% · {}", row.cpu, format_kb(row.mem_kb))
    } else {
        format_kb(row.mem_kb)
    };
    let service = row.service.is_some();
    // Keep PID in the fixed caption column for every process row. Moving it
    // into the subtitle for a service row made PID/CPU jump right on exactly
    // those rows; the 服务 marker now rides in the subtitle beside the load.
    let caption = format!("PID {}", row.pid);
    let subtitle = if service {
        format!("服务 · {load}")
    } else {
        load
    };
    let mut actions = vec![
        json!({ "id": "copy", "title": "复制命令", "kind": "custom", "primary": true }),
        json!({ "id": "copy", "title": "复制", "kind": "custom", "primary": false }),
        json!({ "id": "reveal", "title": "定位", "kind": "custom", "primary": false }),
    ];
    if service {
        actions.push(
            json!({ "id": "stop_service", "title": "停止", "kind": "custom", "primary": false }),
        );
        actions.push(
            json!({ "id": "restart_service", "title": "重启", "kind": "custom", "primary": false }),
        );
    } else {
        actions.push(json!({
            "id": "priority",
            "title": if lowered { "恢复正常优先级" } else { "降低优先级" },
            "kind": "custom",
            "primary": false
        }));
        actions.push(json!({ "id": "kill", "title": "结束", "kind": "custom", "primary": false }));
    }
    json!({
        "id": row_id(row.pid, None),
        "title": row.name,
        "caption": caption,
        "subtitle": subtitle,
        "icon": { "kind": "symbol", "name": "monitor" },
        "actions": actions,
        "source": PLUGIN_ID
    })
}

struct ServiceRow {
    label: String,
    name: String,
    pid: Option<u32>,
    running: bool,
}

impl ServiceRow {
    fn matches(&self, needle: &str) -> bool {
        if needle.is_empty() {
            return true;
        }
        self.name.to_lowercase().contains(needle)
            || self.label.to_lowercase().contains(needle)
            || self.pid.is_some_and(|pid| pid.to_string().contains(needle))
    }
}

fn service_item(row: ServiceRow) -> Value {
    let caption = if row.running {
        "运行中"
    } else {
        "已停止"
    };
    let subtitle = match row.pid {
        Some(pid) => format!("PID {pid}"),
        None => row.label.clone(),
    };
    let mut actions = vec![
        json!({ "id": "copy", "title": "复制名称", "kind": "custom", "primary": true }),
        json!({ "id": "copy", "title": "复制", "kind": "custom", "primary": false }),
    ];
    if row.running {
        actions.push(
            json!({ "id": "stop_service", "title": "停止", "kind": "custom", "primary": false }),
        );
        actions.push(
            json!({ "id": "restart_service", "title": "重启", "kind": "custom", "primary": false }),
        );
    } else {
        actions.push(
            json!({ "id": "start_service", "title": "启动", "kind": "custom", "primary": false }),
        );
    }
    json!({
        "id": service_row_id(&row.label),
        "title": row.name,
        "caption": caption,
        "subtitle": subtitle,
        "icon": { "kind": "symbol", "name": "power" },
        "actions": actions,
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
        &["-Ao", "pid=,ppid=,pcpu=,rss=,ucomm="],
    )?;
    // Which of these processes launchd owns. `brew services list` adds the
    // brew name and the state of stopped services, which launchctl alone
    // cannot say.
    let brew_program = find_brew(reader, writer);
    let brew_services = brew_program
        .as_ref()
        .and_then(|program| shell_lenient(reader, writer, program, &["services", "list"]).ok())
        .unwrap_or_default();
    let launch = shell(reader, writer, "/bin/launchctl", &["list"])?;
    Ok(Snapshot {
        ports: parse_lsof(&ports),
        procs: parse_ps(&procs),
        services: build_services(&launch, &brew_services),
        brew_program,
        at: Some(Instant::now()),
    })
}

/// The brew that answers. Homebrew lives in `/opt/homebrew` on Apple silicon
/// and `/usr/local` on Intel; a Finder-launched app has neither on PATH.
fn find_brew(reader: &mut impl Read, writer: &mut impl Write) -> Option<String> {
    for program in ["/opt/homebrew/bin/brew", "/usr/local/bin/brew", "brew"] {
        if shell_lenient(reader, writer, program, &["--version"]).is_ok() {
            return Some(program.to_string());
        }
    }
    None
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
        services: Vec::new(),
        brew_program: None,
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
        let (Some(pid), Some(ppid), Some(cpu), Some(mem)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let (Ok(pid), Ok(ppid)) = (pid.parse::<u32>(), ppid.parse::<u32>()) else {
            continue;
        };
        let cmd = fields.collect::<Vec<_>>().join(" ");
        if cmd.is_empty() {
            continue;
        }
        procs.push(Proc {
            pid,
            ppid,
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
            // tasklist has no parent pid; Windows services are not matched
            // by ancestry here.
            ppid: 0,
            cpu: 0.0,
            mem_kb,
            cmd: fields[0].to_string(),
        });
    }
    procs
}

/// `launchctl list` rows are `PID\tStatus\tLabel`; a stopped job prints `-`
/// for the pid.
fn parse_launchctl(text: &str) -> Vec<Service> {
    let mut services = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(pid), Some(_status), Some(label)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if pid == "PID" {
            continue;
        }
        // Apple's own agents are hundreds of rows and none of them is the
        // thing a user is trying to stop.
        if label.starts_with("com.apple.") {
            continue;
        }
        let pid = if pid == "-" { None } else { pid.parse().ok() };
        services.push(Service {
            label: label.to_string(),
            pid,
            brew: brew_name(label),
            brew_status: None,
        });
    }
    services
}

fn brew_name(label: &str) -> Option<String> {
    label.strip_prefix("homebrew.mxcl.").map(str::to_string)
}

/// `brew services list` is `Name Status User File`.
fn parse_brew_services(text: &str) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(name), Some(status)) = (fields.next(), fields.next()) else {
            continue;
        };
        if name == "Name" {
            continue;
        }
        rows.push((name.to_string(), status.to_string()));
    }
    rows
}

/// launchctl knows running jobs (and loaded stopped ones); brew knows the
/// brew name and the state of a service that is not loaded at all.
fn build_services(launch: &str, brew: &str) -> Vec<Service> {
    let mut services = parse_launchctl(launch);
    for (name, status) in parse_brew_services(brew) {
        let label = format!("homebrew.mxcl.{name}");
        if let Some(service) = services.iter_mut().find(|service| service.label == label) {
            service.brew = Some(name);
            service.brew_status = Some(status);
        } else {
            services.push(Service {
                label,
                pid: None,
                brew: Some(name),
                brew_status: Some(status),
            });
        }
    }
    services.sort_by_key(|service| service.name().to_lowercase());
    services
}

fn service_row_id(label: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    "service".hash(&mut hasher);
    label.hash(&mut hasher);
    hasher.finish()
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
    error.contains("no such process") || error.contains("os error 3") || error.contains("not found")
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
            "  4242   1   3.5  12000 node /Users/me/app/server.js --port 3000\n   99   1   0.1  45000 postgres -D /opt/pg\n",
        );
        assert_eq!(procs.len(), 2);
        assert_eq!(procs[0].ppid, 1);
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
                procs: parse_ps("4242 1 0.5 1000 node server.js\n"),
                ..Snapshot::default()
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
                procs: parse_ps("1 0 0.1 100 a\n2 1 9.0 10 b\n3 1 0.0 999 c\n"),
                ..Snapshot::default()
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
            short_name(
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --type=renderer"
            ),
            "Google Chrome"
        );
        assert_eq!(
            short_name("C:\\Program Files\\Code.exe --new-window"),
            "Code"
        );
        assert_eq!(short_name("python -m http.server"), "python");
        assert_eq!(short_name(""), "");
    }

    #[test]
    fn a_service_wrapper_marks_the_daemon_it_forks() {
        // brew's mysql job runs mysqld_safe, which forks mysqld: launchd
        // tracks the wrapper's pid, the port belongs to the child.
        let app = App {
            snapshot: Snapshot {
                procs: parse_ps("26865 1 0.0 100 mysqld_safe\n26964 26865 0.5 200 mysqld\n"),
                services: vec![Service {
                    label: "homebrew.mxcl.mysql".into(),
                    pid: Some(26865),
                    brew: Some("mysql".into()),
                    brew_status: Some("started".into()),
                }],
                ..Snapshot::default()
            },
            ..App::default()
        };
        assert_eq!(
            app.service_for_pid(26964).map(|service| service.name()),
            Some("mysql")
        );
    }

    #[test]
    fn launchctl_lists_jobs_with_and_without_pids() {
        let text = "PID\tStatus\tLabel\n-\t0\tcom.apple.foo\n1234\t0\thomebrew.mxcl.mysql\n-\t78\tcom.example.agent\n";
        let services = parse_launchctl(text);
        assert_eq!(services.len(), 2, "Apple's own agents are not listed");
        assert_eq!(services[0].label, "homebrew.mxcl.mysql");
        assert_eq!(services[0].pid, Some(1234));
        assert_eq!(services[0].brew.as_deref(), Some("mysql"));
        assert_eq!(services[1].pid, None);
    }

    #[test]
    fn brew_services_adds_services_launchctl_did_not_load() {
        let launch = "PID\tStatus\tLabel\n1234\t0\thomebrew.mxcl.mysql\n";
        let brew =
            "Name Status User File\nmysql started me ~/x.plist\nredis stopped me ~/y.plist\n";
        let services = build_services(launch, brew);
        assert_eq!(services.len(), 2);
        let mysql = services.iter().find(|s| s.name() == "mysql").unwrap();
        assert!(mysql.running());
        let redis = services.iter().find(|s| s.name() == "redis").unwrap();
        assert!(
            !redis.running(),
            "stopped services still belong in the list"
        );
    }

    #[test]
    fn service_row_ids_are_stable_and_distinct() {
        assert_eq!(
            service_row_id("homebrew.mxcl.mysql"),
            service_row_id("homebrew.mxcl.mysql")
        );
        assert_ne!(
            service_row_id("homebrew.mxcl.mysql"),
            service_row_id("homebrew.mxcl.redis")
        );
    }

    #[test]
    fn app_bundles_are_revealed_as_bundles() {
        assert_eq!(
            bundle_path("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
            "/Applications/Google Chrome.app"
        );
        assert_eq!(
            bundle_path("/opt/homebrew/bin/node"),
            "/opt/homebrew/bin/node"
        );
    }

    #[test]
    fn service_process_rows_keep_pid_in_the_caption_column() {
        let item = proc_item(
            ProcRow {
                pid: 42,
                name: "daemon".to_string(),
                cpu: 1.5,
                mem_kb: 2048,
                cmd: "daemon".to_string(),
                service: Some("daemon".to_string()),
            },
            false,
        );
        assert_eq!(item["caption"], "PID 42");
        assert!(
            item["subtitle"]
                .as_str()
                .is_some_and(|text| text.starts_with("服务 · ")),
            "the service marker belongs beside the load, not in the PID column"
        );
    }

    #[test]
    fn sizes_are_human_readable() {
        assert_eq!(format_kb(512), "512 KB");
        assert_eq!(format_kb(2048), "2 MB");
        assert_eq!(format_kb(3 * 1024 * 1024), "3.0 GB");
    }

    #[test]
    fn process_rows_offer_a_priority_toggle() {
        let row = || ProcRow {
            pid: 77,
            name: "node".into(),
            cpu: 12.0,
            mem_kb: 4096,
            cmd: "node server.js".into(),
            service: None,
        };
        let title = |item: &Value| {
            item["actions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|action| action["id"] == "priority")
                .and_then(|action| action["title"].as_str())
                .map(str::to_string)
        };
        assert_eq!(
            title(&proc_item(row(), false)).as_deref(),
            Some("降低优先级")
        );
        assert_eq!(
            title(&proc_item(row(), true)).as_deref(),
            Some("恢复正常优先级")
        );
        // A service row keeps its stop/restart actions and has no priority toggle.
        let service = ProcRow {
            service: Some("daemon".into()),
            ..row()
        };
        assert!(title(&proc_item(service, false)).is_none());
    }
}

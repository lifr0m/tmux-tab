//! Background server: owns sessions and windows, writes logs, saves state,
//! and brings everything back after a restart (reboot).
//!
//! Like tmux, every window is emulated (vt100) and clients receive rendered
//! screen updates plus a status line on the bottom row.
use crate::logclean::LogWriter;
use crate::proto::*;
use crate::util::*;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::num::NonZeroU16;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

const BACKPRESSURE: usize = 1 << 20; // skip rendering while a client has this much unsent
const FRAME: Duration = Duration::from_millis(16);

type Shared = Arc<Mutex<Server>>;

fn lock(s: &Shared) -> MutexGuard<'_, Server> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v.max(1)).unwrap()
}

struct Window {
    id: u64,
    name: String,
    named: bool, // name set by the user (otherwise: name of the running program)
    cwd: String,
    cmd: String,
    pending: Option<String>, // command being restored after a reboot
    delay: u64,              // seconds to wait after a reboot before starting the command
    waiting: bool,           // counting down that delay right now
    cancel: bool,            // Ctrl+C pressed during the countdown
    writer: Arc<File>,
    child: Option<Child>,
    pid: i32,
    parser: vt100::Parser,
    log: LogWriter,
    dir: PathBuf,
}

impl Window {
    fn feed(&mut self, data: &[u8]) {
        self.parser.process(data);
        self.log.feed(data);
    }

    fn note(&mut self, text: &str) {
        self.feed(format!("\r\n\x1b[2m{text}\x1b[0m\r\n").as_bytes());
    }

    fn fg_name(&self) -> String {
        let pg = unsafe { libc::tcgetpgrp(self.writer.as_raw_fd()) };
        let pid = if pg > 0 { pg } else { self.pid };
        let n = read_text(Path::new(&format!("/proc/{pid}/comm"))).trim().to_string();
        if n.is_empty() { "bash".into() } else { n }
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        let (r, c) = self.parser.screen().size();
        if (r.get(), c.get()) == (rows, cols) {
            return;
        }
        self.parser.screen_mut().set_size(nz(rows), nz(cols));
        let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        unsafe { libc::ioctl(self.writer.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
    }
}

struct Session {
    id: u64,
    name: String,
    windows: Vec<u64>,
    active: u64,
    last: Option<u64>,
    rows: u16, // size of the client terminal; windows get rows - 1 (status line)
    cols: u16,
}

struct Client {
    session: u64,
    tx: mpsc::Sender<Vec<u8>>,
    queued: Arc<AtomicUsize>,
    paused: bool,
    rows: u16,
    full: bool,  // next frame must redraw everything
    dirty: bool, // window content changed since the last frame
    prev: Option<vt100::Screen>,
    last_status: String,
}

impl Client {
    fn send(&self, data: Vec<u8>) {
        self.queued.fetch_add(data.len(), Ordering::Relaxed);
        let _ = self.tx.send(data);
    }
}

pub struct Server {
    sessions: Vec<Session>,
    windows: HashMap<u64, Window>,
    clients: HashMap<u64, Client>,
    next_id: u64,
    next_sid: u64,
    next_cid: u64,
    frozen: bool,
    last_state: String,
    stop: Arc<AtomicBool>,
    host: String,
}

fn openpty(rows: u16, cols: u16) -> io::Result<(File, File)> {
    let (mut m, mut s) = (0, 0);
    let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    if unsafe { libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null(), &ws) } != 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe {
        libc::fcntl(m, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(s, libc::F_SETFD, libc::FD_CLOEXEC);
        Ok((File::from_raw_fd(m), File::from_raw_fd(s)))
    }
}

fn log_tail(path: &Path, n: u64) -> Vec<u8> {
    let Ok(mut f) = File::open(path) else { return Vec::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(n)));
    let mut data = Vec::new();
    let _ = f.read_to_end(&mut data);
    if len > n {
        if let Some(p) = data.iter().position(|&b| b == b'\n') {
            data.drain(..=p);
        }
    }
    let mut out = Vec::with_capacity(data.len() + data.len() / 20);
    for b in data {
        if b == b'\n' {
            out.push(b'\r');
        }
        out.push(b);
    }
    out
}

impl Server {
    fn session_idx(&self, sid: u64) -> Option<usize> {
        self.sessions.iter().position(|s| s.id == sid)
    }
    fn find_session(&self, name: &str) -> Option<usize> {
        self.sessions.iter().position(|s| s.name == name)
    }
    fn session_of_window(&self, wid: u64) -> Option<usize> {
        self.sessions.iter().position(|s| s.windows.contains(&wid))
    }

    fn add_session(&mut self, name: &str, rows: u16, cols: u16) -> u64 {
        let id = self.next_sid;
        self.next_sid += 1;
        self.sessions.push(Session { id, name: name.into(), windows: vec![], active: 0, last: None, rows, cols });
        id
    }

    fn spawn_window(&mut self, sh: &Shared, sid: u64, id: Option<u64>, cwd: &str, restore: Option<String>, name: Option<String>, delay: u64) -> io::Result<u64> {
        let si = self.session_idx(sid).ok_or_else(|| io::Error::other("no such session"))?;
        let id = id.unwrap_or_else(|| {
            let i = self.next_id;
            self.next_id += 1;
            i
        });
        let (rows, cols, sname) = (self.sessions[si].rows.saturating_sub(1).max(1), self.sessions[si].cols, self.sessions[si].name.clone());
        let dir = windows_dir().join(id.to_string());
        fs::create_dir_all(&dir)?;
        for f in ["cmd", "cwd"] {
            let _ = fs::remove_file(dir.join(f));
        }
        let cwd = if Path::new(cwd).is_dir() { cwd.to_string() } else { home() };

        let (master, slave) = openpty(rows, cols)?;
        let mut cmd = Command::new("bash");
        cmd.arg("--rcfile").arg(rcfile()).arg("-i").current_dir(&cwd)
            .env("TAB_STATE_DIR", &dir).env("TAB_SESSION", &sname).env("TAB_WINDOW", id.to_string())
            .env("TERM", "xterm-256color")
            .stdin(Stdio::from(slave.try_clone()?)).stdout(Stdio::from(slave.try_clone()?)).stderr(Stdio::from(slave));
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        drop(cmd); // close our copy of the slave, otherwise we never see the window close
        let pid = child.id() as i32;
        let mut reader = master.try_clone()?;

        let logpath = dir.join("log");
        let mut parser = vt100::Parser::new(nz(rows), nz(cols), 0);
        parser.process(&log_tail(&logpath, 48 * 1024)); // show what was there before the reboot
        let mut w = Window {
            id, named: name.is_some(), name: name.unwrap_or_else(|| "bash".into()), cwd, cmd: String::new(),
            pending: restore.clone(), delay, waiting: false, cancel: false, writer: Arc::new(master), child: Some(child), pid, parser,
            log: LogWriter::open(&logpath)?, dir: dir.clone(),
        };
        let stamp = now("%Y-%m-%d %H:%M:%S");
        match &restore {
            Some(c) => w.note(&format!("── {stamp} · restarted after reboot: {c} ──")),
            None => w.note(&format!("── {stamp} · window created ──")),
        }
        self.windows.insert(id, w);
        let s = &mut self.sessions[si];
        let pos = s.windows.iter().position(|&x| x == s.active).map(|p| p + 1).unwrap_or(s.windows.len());
        s.windows.insert(pos, id);
        if s.windows.len() > 1 {
            s.last = Some(s.active);
        }
        s.active = id;
        self.mark_session(sid, false);

        let sh2 = sh.clone();
        thread::spawn(move || {
            let mut buf = vec![0u8; 65536];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => lock(&sh2).on_output(id, &buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            lock(&sh2).close_window(id);
        });
        if let Some(c) = restore {
            let sh2 = sh.clone();
            thread::spawn(move || {
                let t = Instant::now();
                while !dir.join("cwd").exists() && t.elapsed() < Duration::from_secs(30) {
                    thread::sleep(Duration::from_millis(200)); // wait for the first bash prompt
                }
                let delay = lock(&sh2).windows.get(&id).map(|w| w.delay).unwrap_or(0);
                if delay > 0 {
                    {
                        let mut s = lock(&sh2);
                        s.window_note(id, &format!("── starting in {}: {c}  (Ctrl+C to cancel) ──", fmt_delay(delay)));
                        if let Some(w) = s.windows.get_mut(&id) {
                            w.waiting = true;
                        }
                    }
                    let t = Instant::now();
                    loop {
                        thread::sleep(Duration::from_millis(200));
                        let s = lock(&sh2);
                        match s.windows.get(&id) {
                            None => return,
                            Some(w) if w.cancel => break,
                            _ if t.elapsed() >= Duration::from_secs(delay) => break,
                            _ => {}
                        }
                    }
                    let mut s = lock(&sh2);
                    let cancelled = s.windows.get(&id).is_some_and(|w| w.cancel);
                    if let Some(w) = s.windows.get_mut(&id) {
                        w.waiting = false;
                    }
                    if cancelled {
                        s.window_note(id, "── start cancelled ──");
                        if let Some(w) = s.windows.get_mut(&id) {
                            w.pending = None;
                        }
                        return;
                    }
                }
                let wr = lock(&sh2).windows.get(&id).map(|w| w.writer.clone());
                if let Some(wr) = wr {
                    let _ = (&*wr).write_all(format!("{c}\n").as_bytes());
                }
                thread::sleep(Duration::from_secs(5));
                if let Some(w) = lock(&sh2).windows.get_mut(&id) {
                    w.pending = None;
                }
            });
        }
        Ok(id)
    }

    fn on_output(&mut self, id: u64, data: &[u8]) {
        let Some(w) = self.windows.get_mut(&id) else { return };
        w.feed(data);
        if let Some(si) = self.session_of_window(id) {
            if self.sessions[si].active == id {
                let sid = self.sessions[si].id;
                for c in self.clients.values_mut().filter(|c| c.session == sid) {
                    c.dirty = true;
                }
            }
        }
    }

    /// Print a dim service line into a window (and its log).
    fn window_note(&mut self, id: u64, text: &str) {
        if let Some(w) = self.windows.get_mut(&id) {
            w.note(text);
            self.on_output(id, b"");
        }
    }

    fn set_delay(&mut self, id: u64, secs: u64) {
        if let Some(w) = self.windows.get_mut(&id) {
            w.delay = secs;
        }
        if let Some(si) = self.session_of_window(id) {
            self.push_status(si);
        }
        self.save_state();
    }

    /// Ask for a new frame for every client of the session (`full` = redraw from scratch).
    fn mark_session(&mut self, sid: u64, full: bool) {
        for c in self.clients.values_mut().filter(|c| c.session == sid) {
            c.dirty = true;
            c.full |= full;
        }
    }

    /// tmux-style status line: `[session] 0:api* 1:worker-` … `"host" 22:53 17-Dec-26`.
    fn status_line(&self, si: usize, cols: usize) -> String {
        let s = &self.sessions[si];
        let mut left = format!("[{}] ", s.name);
        for (i, id) in s.windows.iter().enumerate() {
            let name = self.windows.get(id).map(|w| w.name.as_str()).unwrap_or("?");
            let mark = if *id == s.active { "*" } else if Some(*id) == s.last { "-" } else { " " };
            left += &format!("{i}:{name}{mark} ");
        }
        let right = format!("\"{}\" {}", self.host, now("%H:%M %d-%b-%y"));
        let (ln, rn) = (left.chars().count(), right.chars().count());
        let line = if ln + rn + 1 <= cols {
            format!("{left}{}{right}", " ".repeat(cols - ln - rn))
        } else {
            let t: String = left.chars().take(cols).collect();
            let n = t.chars().count();
            t + &" ".repeat(cols - n)
        };
        line
    }

    /// Build and send frames to clients that need one. Runs every ~16 ms.
    fn render(&mut self) {
        let ids: Vec<u64> = self.clients.keys().copied().collect();
        for cid in ids {
            let c = &self.clients[&cid];
            if c.paused || c.queued.load(Ordering::Relaxed) > BACKPRESSURE {
                continue;
            }
            let Some(si) = self.session_idx(c.session) else { continue };
            let s = &self.sessions[si];
            let Some(w) = self.windows.get(&s.active) else { continue };
            let scr = w.parser.screen();
            let status = self.status_line(si, s.cols as usize);
            let size_changed = c.prev.as_ref().is_some_and(|p| p.size() != scr.size());
            let full = c.full || c.prev.is_none() || size_changed;
            if !full && !c.dirty && status == c.last_status {
                continue;
            }
            let mut out = Vec::with_capacity(4096);
            out.extend_from_slice(b"\x1b[?25l");
            if full {
                out.extend_from_slice(b"\x1b[0m\x1b[H\x1b[2J");
                out.extend_from_slice(scr.state_formatted().as_bytes());
            } else if c.dirty {
                out.extend_from_slice(scr.state_diff(c.prev.as_ref().unwrap()).as_bytes());
            }
            out.extend_from_slice(format!("\x1b[{};1H\x1b[0;30;42m{status}\x1b[0m", c.rows).as_bytes());
            out.extend_from_slice(scr.cursor_state_formatted().as_bytes());
            out.extend_from_slice(scr.attributes_formatted().as_bytes());
            let prev = (full || c.dirty).then(|| scr.clone());
            let c = self.clients.get_mut(&cid).unwrap();
            c.send(frame(OUT, &out));
            if let Some(p) = prev {
                c.prev = Some(p);
            }
            c.full = false;
            c.dirty = false;
            c.last_status = status;
        }
    }

    fn status(&self, si: usize) -> Value {
        let s = &self.sessions[si];
        let wins: Vec<Value> = s.windows.iter().enumerate().filter_map(|(i, id)| {
            let w = self.windows.get(id)?;
            Some(json!({"index": i, "id": w.id, "name": w.name, "cmd": w.pending.clone().unwrap_or_else(|| w.cmd.clone()),
                        "cwd": w.cwd, "dir": w.dir, "active": *id == s.active, "delay": w.delay}))
        }).collect();
        let clients = self.clients.values().filter(|c| c.session == s.id).count();
        json!({"name": s.name, "clients": clients, "windows": wins})
    }

    fn push_status(&self, si: usize) {
        let f = json_frame(STATUS, &self.status(si));
        let sid = self.sessions[si].id;
        for c in self.clients.values().filter(|c| c.session == sid) {
            c.send(f.clone());
        }
    }

    fn resize_session(&mut self, si: usize, rows: u16, cols: u16) {
        let s = &mut self.sessions[si];
        s.rows = rows;
        s.cols = cols;
        let sid = s.id;
        for id in s.windows.clone() {
            if let Some(w) = self.windows.get_mut(&id) {
                w.resize(rows.saturating_sub(1).max(1), cols);
            }
        }
        self.mark_session(sid, true);
    }

    fn select(&mut self, si: usize, id: u64) {
        let s = &mut self.sessions[si];
        if s.windows.contains(&id) && s.active != id {
            s.last = Some(s.active);
            s.active = id;
        }
        let sid = s.id;
        self.mark_session(sid, false);
        self.push_status(si);
    }

    fn kill_window(&self, id: u64) {
        if let Some(w) = self.windows.get(&id) {
            let pid = w.pid;
            signal_session(pid, libc::SIGHUP);
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(3));
                if !session_pids(pid).is_empty() {
                    signal_session(pid, libc::SIGKILL);
                }
            });
        }
    }

    fn close_window(&mut self, id: u64) {
        let Some(mut w) = self.windows.remove(&id) else { return };
        let pid = w.pid;
        signal_session(pid, libc::SIGHUP);
        let child = w.child.take();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(3));
            if !session_pids(pid).is_empty() {
                signal_session(pid, libc::SIGKILL);
            }
            if let Some(mut c) = child {
                let _ = c.wait();
            }
        });
        w.note(&format!("── {} · window closed ──", now("%Y-%m-%d %H:%M:%S")));
        w.log.finish();
        let Some(si) = self.session_of_window(id) else { return };
        let s = &mut self.sessions[si];
        let pos = s.windows.iter().position(|&x| x == id).unwrap();
        s.windows.remove(pos);
        if s.last == Some(id) {
            s.last = None;
        }
        let sid = s.id;
        if s.windows.is_empty() {
            let msg = format!("Session \"{}\" closed: no windows left.", s.name);
            self.sessions.remove(si);
            self.drop_clients(|c| c.session == sid, &msg);
        } else {
            if s.active == id {
                s.active = s.last.take().unwrap_or(s.windows[pos.min(s.windows.len() - 1)]);
            }
            self.mark_session(sid, false);
            self.push_status(si);
        }
    }

    fn drop_clients(&mut self, pred: impl Fn(&Client) -> bool, msg: &str) {
        let ids: Vec<u64> = self.clients.iter().filter(|(_, c)| pred(c)).map(|(k, _)| *k).collect();
        for k in ids {
            if let Some(c) = self.clients.remove(&k) {
                c.send(frame(EXIT, msg.as_bytes()));
            }
        }
    }

    /// Once a second: which commands are running and where, who exited; save state.
    fn refresh(&mut self) {
        let mut dead = Vec::new();
        let mut renamed = Vec::new();
        for (id, w) in self.windows.iter_mut() {
            w.cmd = read_text(&w.dir.join("cmd"));
            let cwd = read_text(&w.dir.join("cwd"));
            if !cwd.is_empty() {
                w.cwd = cwd;
            }
            if let Some(c) = w.child.as_mut() {
                if !matches!(c.try_wait(), Ok(None)) {
                    dead.push(*id);
                    continue;
                }
            }
            if !w.named {
                let n = w.fg_name();
                if n != w.name {
                    w.name = n;
                    renamed.push(*id);
                }
            }
        }
        for id in dead {
            self.close_window(id);
        }
        let mut touched: Vec<usize> = renamed.iter().filter_map(|id| self.session_of_window(*id)).collect();
        touched.dedup();
        for si in touched {
            self.push_status(si);
        }
        self.save_state();
    }

    fn save_state(&mut self) {
        if self.frozen {
            return;
        }
        let sessions: Vec<Value> = self.sessions.iter().map(|s| {
            let wins: Vec<Value> = s.windows.iter().filter_map(|id| self.windows.get(id)).map(|w| json!({
                "id": w.id, "name": if w.named { Some(&w.name) } else { None }, "cwd": w.cwd,
                "cmd": w.pending.clone().unwrap_or_else(|| w.cmd.clone()), "delay": w.delay,
            })).collect();
            json!({"name": s.name, "active": s.windows.iter().position(|&x| x == s.active).unwrap_or(0), "windows": wins})
        }).collect();
        let text = serde_json::to_string_pretty(&json!({"next_id": self.next_id, "sessions": sessions})).unwrap();
        if text == self.last_state {
            return;
        }
        let tmp = state_file().with_extension("tmp");
        let ok = File::create(&tmp).and_then(|mut f| { f.write_all(text.as_bytes())?; f.sync_all() })
            .and_then(|_| fs::rename(&tmp, state_file()));
        if ok.is_ok() {
            self.last_state = text;
        }
    }

    fn restore(&mut self, sh: &Shared) {
        let v: Value = serde_json::from_str(&read_text(&state_file())).unwrap_or(json!({}));
        self.next_id = v["next_id"].as_u64().unwrap_or(1).max(1);
        for s in v["sessions"].as_array().cloned().unwrap_or_default() {
            let name = s["name"].as_str().unwrap_or("");
            if !valid_name(name) || self.find_session(name).is_some() {
                continue;
            }
            let sid = self.add_session(name, 41, 160);
            for w in s["windows"].as_array().cloned().unwrap_or_default() {
                let id = w["id"].as_u64().unwrap_or(self.next_id);
                self.next_id = self.next_id.max(id + 1);
                let cmd = w["cmd"].as_str().unwrap_or("").trim().to_string();
                let r = self.spawn_window(sh, sid, Some(id), w["cwd"].as_str().unwrap_or(""),
                    (!cmd.is_empty()).then_some(cmd), w["name"].as_str().map(String::from), w["delay"].as_u64().unwrap_or(0));
                if let Err(e) = r {
                    eprintln!("tab: failed to restore window {id} of session {name}: {e}");
                }
            }
            let si = self.session_idx(sid).unwrap();
            let s2 = &mut self.sessions[si];
            if s2.windows.is_empty() {
                self.sessions.remove(si);
            } else {
                let a = s["active"].as_u64().unwrap_or(0) as usize;
                s2.active = s2.windows[a.min(s2.windows.len() - 1)];
                s2.last = None;
            }
        }
    }

    fn list(&self) -> Value {
        json!({"sessions": (0..self.sessions.len()).map(|i| self.status(i)).collect::<Vec<_>>()})
    }

    fn message(&self, cid: u64, text: &str) {
        if let Some(c) = self.clients.get(&cid) {
            c.send(frame(MSG, text.as_bytes()));
        }
    }

    /// Commands from the client (after Ctrl+X).
    fn control(&mut self, sh: &Shared, cid: u64, v: &Value) {
        let Some(c) = self.clients.get(&cid) else { return };
        let Some(si) = self.session_idx(c.session) else { return };
        let s = &self.sessions[si];
        let (sid, active, wins) = (s.id, s.active, s.windows.clone());
        let idx = wins.iter().position(|&x| x == active).unwrap_or(0);
        match v["op"].as_str().unwrap_or("") {
            "new_window" => {
                let cwd = self.windows.get(&active).map(|w| w.cwd.clone()).unwrap_or_else(home);
                match self.spawn_window(sh, sid, None, &cwd, None, None, 0) {
                    Ok(_) => {
                        self.push_status(si);
                        self.save_state();
                    }
                    Err(e) => self.message(cid, &format!("Failed to create window: {e}")),
                }
            }
            "select" => {
                let i = v["index"].as_u64().unwrap_or(0) as usize;
                match wins.get(i) {
                    Some(&id) => self.select(si, id),
                    None => self.message(cid, &format!("No window {i}")),
                }
            }
            "next" => self.select(si, wins[(idx + 1) % wins.len()]),
            "prev" => self.select(si, wins[(idx + wins.len() - 1) % wins.len()]),
            "last" => match self.sessions[si].last.filter(|l| wins.contains(l)) {
                Some(l) => self.select(si, l),
                None => self.message(cid, "No previous window"),
            },
            "rename_window" => {
                let n: String = v["name"].as_str().unwrap_or("").trim().chars().filter(|c| !c.is_control()).take(30).collect();
                if let Some(w) = self.windows.get_mut(&active) {
                    w.named = !n.is_empty();
                    w.name = if n.is_empty() { w.fg_name() } else { n };
                }
                self.push_status(si);
                self.save_state();
            }
            "rename_session" => {
                let n = v["name"].as_str().unwrap_or("").trim().to_string();
                if !valid_name(&n) {
                    self.message(cid, NAME_RULE);
                } else if self.find_session(&n).is_some_and(|i| i != si) {
                    self.message(cid, &format!("Session \"{n}\" already exists"));
                } else {
                    self.sessions[si].name = n;
                    self.push_status(si);
                    self.save_state();
                }
            }
            "kill_window" => self.kill_window(active),
            "set_delay" => self.set_delay(active, v["seconds"].as_u64().unwrap_or(0)),
            "redraw" => self.clients.get_mut(&cid).unwrap().full = true,
            "redraw_status" => self.clients.get_mut(&cid).unwrap().last_status.clear(),
            "pause" => self.clients.get_mut(&cid).unwrap().paused = true,
            "resume" => {
                let c = self.clients.get_mut(&cid).unwrap();
                c.paused = false;
                c.full = true;
                self.push_status(si);
            }
            _ => {}
        }
    }
}

fn reply(w: &mut UnixStream, v: Value) {
    let _ = w.write_all(&json_frame(JSON, &v));
}

fn handle_conn(sh: Shared, stream: UnixStream) {
    let Ok(mut rd) = stream.try_clone() else { return };
    let mut wr = stream;
    let Ok((_, data)) = read_frame(&mut rd) else { return };
    let req: Value = serde_json::from_slice(&data).unwrap_or(Value::Null);
    let name = req["name"].as_str().unwrap_or("").to_string();
    match req["op"].as_str().unwrap_or("") {
        "ping" => reply(&mut wr, json!({"ok": true})),
        "list" => {
            let v = lock(&sh).list();
            reply(&mut wr, v)
        }
        "quit" => {
            reply(&mut wr, json!({"ok": true}));
            lock(&sh).stop.store(true, Ordering::SeqCst);
        }
        "kill" => {
            let s = lock(&sh);
            match s.find_session(&name) {
                Some(si) => {
                    for id in s.sessions[si].windows.clone() {
                        s.kill_window(id);
                    }
                    reply(&mut wr, json!({"ok": true}));
                }
                None => reply(&mut wr, json!({"error": format!("no session \"{name}\"")})),
            }
        }
        "set_delay" => {
            let mut s = lock(&sh);
            let id = s.find_session(&name).and_then(|si| {
                let ss = &s.sessions[si];
                match req["index"].as_u64() {
                    Some(i) => ss.windows.get(i as usize).copied(),
                    None => Some(ss.active),
                }
            });
            match id {
                Some(id) => {
                    s.set_delay(id, req["seconds"].as_u64().unwrap_or(0));
                    reply(&mut wr, json!({"ok": true}));
                }
                None => reply(&mut wr, json!({"error": format!("no such window: {name}")})),
            }
        }
        "new" | "attach" => attach(sh, wr, rd, &req),
        _ => reply(&mut wr, json!({"error": "unknown request"})),
    }
}

fn attach(sh: Shared, mut wr: UnixStream, mut rd: UnixStream, req: &Value) {
    let name = req["name"].as_str().unwrap_or("");
    let rows = req["rows"].as_u64().unwrap_or(41).clamp(3, 1000) as u16;
    let cols = req["cols"].as_u64().unwrap_or(160).clamp(10, 1000) as u16;
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let queued = Arc::new(AtomicUsize::new(0));
    let cid;
    {
        let mut s = lock(&sh);
        let si = if req["op"] == "new" {
            if !valid_name(name) {
                return reply(&mut wr, json!({"error": NAME_RULE}));
            }
            if s.find_session(name).is_some() {
                return reply(&mut wr, json!({"error": format!("session \"{name}\" already exists. Attach: tab attach {name}")}));
            }
            let sid = s.add_session(name, rows, cols);
            if let Err(e) = s.spawn_window(&sh, sid, None, req["cwd"].as_str().unwrap_or(""), None, None, 0) {
                let i = s.session_idx(sid).unwrap();
                s.sessions.remove(i);
                return reply(&mut wr, json!({"error": format!("failed to start bash: {e}")}));
            }
            s.save_state();
            if req["detached"] == true {
                return reply(&mut wr, json!({"ok": true}));
            }
            s.session_idx(sid).unwrap()
        } else {
            match s.find_session(name) {
                Some(i) => i,
                None => {
                    let names: Vec<&str> = s.sessions.iter().map(|x| x.name.as_str()).collect();
                    let hint = if names.is_empty() { "no sessions; create one: tab new NAME".to_string() } else { format!("existing: {}", names.join(", ")) };
                    return reply(&mut wr, json!({"error": format!("no session \"{name}\" ({hint})")}));
                }
            }
        };
        if let Some(i) = req["window"].as_u64() {
            if let Some(&id) = s.sessions[si].windows.get(i as usize) {
                let ss = &mut s.sessions[si];
                if ss.active != id {
                    ss.last = Some(ss.active);
                    ss.active = id;
                }
            }
        }
        reply(&mut wr, json!({"ok": true}));
        cid = s.next_cid;
        s.next_cid += 1;
        let c = Client {
            session: s.sessions[si].id, tx, queued: queued.clone(), paused: false, rows,
            full: true, dirty: true, prev: None, last_status: String::new(),
        };
        s.clients.insert(cid, c);
        s.resize_session(si, rows, cols);
        s.push_status(si);
    }
    thread::spawn(move || {
        for data in rx {
            if wr.write_all(&data).is_err() {
                break;
            }
            queued.fetch_sub(data.len(), Ordering::Relaxed);
        }
        let _ = wr.shutdown(std::net::Shutdown::Both);
    });
    while let Ok((kind, data)) = read_frame(&mut rd) {
        match kind {
            INPUT => {
                let w = {
                    let mut s = lock(&sh);
                    let active = s.clients.get(&cid).and_then(|c| s.session_idx(c.session)).map(|si| s.sessions[si].active);
                    active.and_then(|a| s.windows.get_mut(&a)).map(|w| {
                        if w.waiting && data.contains(&3) {
                            w.cancel = true; // Ctrl+C during the restart countdown
                        }
                        w.writer.clone()
                    })
                };
                if let Some(w) = w {
                    let _ = (&*w).write_all(&data);
                }
            }
            RESIZE => {
                let v: Value = serde_json::from_slice(&data).unwrap_or_default();
                let (r, c) = (v[0].as_u64().unwrap_or(41) as u16, v[1].as_u64().unwrap_or(160) as u16);
                let mut s = lock(&sh);
                if let Some(cl) = s.clients.get_mut(&cid) {
                    cl.rows = r.clamp(3, 1000);
                }
                if let Some(si) = s.clients.get(&cid).and_then(|c| s.session_idx(c.session)) {
                    s.resize_session(si, r.clamp(3, 1000), c.clamp(10, 1000));
                }
            }
            CTRL => {
                let v: Value = serde_json::from_slice(&data).unwrap_or_default();
                lock(&sh).control(&sh, cid, &v);
            }
            _ => {}
        }
    }
    let mut s = lock(&sh);
    if let Some(c) = s.clients.remove(&cid) {
        if let Some(si) = s.session_idx(c.session) {
            s.push_status(si);
        }
    }
}

fn system_lang() -> String {
    for p in ["/etc/default/locale", "/etc/locale.conf"] {
        for line in read_text(Path::new(p)).lines() {
            if let Some(v) = line.strip_prefix("LANG=") {
                return v.trim_matches('"').to_string();
            }
        }
    }
    "C.UTF-8".into()
}

pub fn run() -> i32 {
    let _ = fs::create_dir_all(windows_dir());
    let Ok(lockf) = File::create(base().join("server.lock")) else {
        eprintln!("tab: cannot write to {}", base().display());
        return 1;
    };
    if unsafe { libc::flock(lockf.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        eprintln!("tab: server is already running");
        return 1;
    }
    if std::env::var_os("LANG").is_none() {
        std::env::set_var("LANG", system_lang());
    }
    if let Err(e) = fs::write(rcfile(), BASHRC) {
        eprintln!("tab: failed to write {}: {e}", rcfile().display());
        return 1;
    }
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [libc::SIGTERM, libc::SIGINT] {
        let _ = signal_hook::flag::register(sig, stop.clone());
    }
    let _ = signal_hook::flag::register(libc::SIGHUP, Arc::new(AtomicBool::new(false)));

    let host = read_text(Path::new("/proc/sys/kernel/hostname")).trim().to_string();
    let sh: Shared = Arc::new(Mutex::new(Server {
        sessions: vec![], windows: HashMap::new(), clients: HashMap::new(), next_id: 1, next_sid: 1, next_cid: 1,
        frozen: false, last_state: String::new(), stop: stop.clone(), host,
    }));
    {
        let mut s = lock(&sh);
        s.restore(&sh);
        s.save_state();
    }
    let _ = fs::remove_file(sock());
    let listener = match UnixListener::bind(sock()) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("tab: failed to open {}: {e}", sock().display());
            return 1;
        }
    };
    let _ = fs::set_permissions(sock(), fs::Permissions::from_mode(0o600));
    {
        let sh = sh.clone();
        thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let sh = sh.clone();
                thread::spawn(move || handle_conn(sh, conn));
            }
        });
    }
    let mut last = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        thread::sleep(FRAME);
        let mut s = lock(&sh);
        s.render();
        if last.elapsed() >= Duration::from_secs(1) {
            s.refresh();
            last = Instant::now();
        }
    }

    // Shutdown (reboot): first record what was running, then never touch the state again.
    {
        let mut s = lock(&sh);
        s.refresh();
        s.frozen = true;
        s.drop_clients(|_| true, "tab server stopped (reboot?). Sessions and running commands come back when it starts again.");
        for w in s.windows.values() {
            signal_session(w.pid, libc::SIGHUP);
        }
    }
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(100));
        let mut s = lock(&sh);
        s.refresh();
        if s.windows.is_empty() {
            break;
        }
    }
    for w in lock(&sh).windows.values() {
        signal_session(w.pid, libc::SIGKILL);
    }
    thread::sleep(Duration::from_millis(200)); // let clients receive the message
    let _ = fs::remove_file(sock());
    0
}

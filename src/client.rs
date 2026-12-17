//! Клиент: команды tab new/attach/ls/…, подключение к сессии и управление через Ctrl+X.
use crate::logclean::strip_sgr;
use crate::proto::*;
use crate::util::*;
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

const PREFIX: u8 = 0x18; // Ctrl+X
const TERM_RESET: &str = "\x1b[0m\x1b[?25h\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?1l\x1b>";

// ───────────────────────── связь с сервером ─────────────────────────

fn connect() -> io::Result<UnixStream> {
    UnixStream::connect(sock())
}

fn request(v: Value) -> Result<Value, String> {
    let mut s = connect().map_err(|_| "сервер tab не запущен".to_string())?;
    s.write_all(&json_frame(JSON, &v)).map_err(|e| e.to_string())?;
    let (_, data) = read_frame(&mut s).map_err(|e| e.to_string())?;
    let r: Value = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
    match r["error"].as_str() {
        Some(e) => Err(e.to_string()),
        None => Ok(r),
    }
}

fn alive() -> bool {
    request(json!({"op": "ping"})).is_ok()
}

fn has_systemd() -> bool {
    Path::new("/run/systemd/system").is_dir()
}

fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

fn unit_path() -> PathBuf {
    if is_root() {
        PathBuf::from("/etc/systemd/system/tab.service")
    } else {
        Path::new(&home()).join(".config/systemd/user/tab.service")
    }
}

fn systemctl(args: &[&str]) -> Result<(), String> {
    let mut c = Command::new("systemctl");
    if !is_root() {
        c.arg("--user");
    }
    let out = c.args(args).output().map_err(|e| e.to_string())?;
    if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_string()) }
}

fn exe() -> String {
    std::env::current_exe().and_then(|p| p.canonicalize()).map(|p| p.display().to_string()).unwrap_or_else(|_| "tab".into())
}

/// Запустить сервер, если он не запущен. Сервер сам поднимает сохранённые сессии.
fn ensure_server() -> Result<(), String> {
    if !alive() {
        if has_systemd() && unit_path().exists() {
            let _ = systemctl(&["start", "tab.service"]);
        } else {
            let _ = fs::create_dir_all(base());
            let log = File::options().create(true).append(true).open(base().join("server.log")).map_err(|e| e.to_string())?;
            let mut c = Command::new(exe());
            c.arg("server").current_dir(home()).stdin(Stdio::null())
                .stdout(log.try_clone().map_err(|e| e.to_string())?).stderr(log);
            unsafe {
                c.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
            c.spawn().map_err(|e| format!("не удалось запустить сервер: {e}"))?;
        }
        for _ in 0..50 {
            if alive() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        if !alive() {
            return Err(format!("сервер не запустился, см. {}", base().join("server.log").display()));
        }
    }
    if has_systemd() && !unit_path().exists() {
        eprintln!("\x1b[33mВнимание: автозапуск после перезагрузки не включён. Включить: tab install\x1b[0m");
    }
    Ok(())
}

fn fail(msg: impl std::fmt::Display) -> i32 {
    eprintln!("tab: {msg}");
    1
}

fn cwd() -> String {
    std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_else(|_| home())
}

fn nested() -> Option<String> {
    std::env::var("TAB_SESSION").ok().filter(|s| !s.is_empty())
}

// ───────────────────────── команды ─────────────────────────

pub fn cmd_new(name: &str, detached: bool) -> i32 {
    if !valid_name(name) {
        return fail("имя сессии: буквы, цифры, «-», «_», «.» (до 40 символов)");
    }
    if !detached {
        if let Some(s) = nested() {
            return fail(format!("вы уже внутри сессии «{s}». Создайте её из обычного терминала или используйте: tab new -d {name}"));
        }
        if !isatty(0) || !isatty(1) {
            return fail("нужен терминал. Создать в фоне: tab new -d ИМЯ");
        }
    }
    if let Err(e) = ensure_server() {
        return fail(e);
    }
    if detached {
        return match request(json!({"op": "new", "name": name, "cwd": cwd(), "detached": true, "rows": 40, "cols": 160})) {
            Ok(_) => {
                println!("Сессия «{name}» создана. Подключиться: tab attach {name}");
                0
            }
            Err(e) => fail(e),
        };
    }
    run(name.to_string(), "new")
}

pub fn cmd_attach(name: &str) -> i32 {
    if let Some(s) = nested() {
        return fail(format!("вы уже внутри сессии «{s}». Переключиться: Ctrl+X w"));
    }
    if !isatty(0) || !isatty(1) {
        return fail("нужен терминал");
    }
    if let Err(e) = ensure_server() {
        return fail(e);
    }
    run(name.to_string(), "attach")
}

pub fn cmd_ls() -> i32 {
    if let Err(e) = ensure_server() {
        return fail(e);
    }
    let list = match request(json!({"op": "list"})) {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    let sessions = list["sessions"].as_array().cloned().unwrap_or_default();
    if sessions.is_empty() {
        println!("Сессий нет. Создать: tab new ИМЯ");
    }
    for s in sessions {
        let n = s["clients"].as_u64().unwrap_or(0);
        let att = if n > 0 { "  \x1b[33m(подключена)\x1b[0m" } else { "" };
        println!("\x1b[1m{}\x1b[0m{att}", s["name"].as_str().unwrap_or(""));
        print_windows(&s, None);
    }
    0
}

fn print_windows(s: &Value, numbered_from: Option<usize>) {
    let wins = s["windows"].as_array().cloned().unwrap_or_default();
    let w = wins.iter().map(|w| w["name"].as_str().unwrap_or("").chars().count()).max().unwrap_or(4);
    for (k, win) in wins.iter().enumerate() {
        let cmd = win["cmd"].as_str().unwrap_or("");
        let cmd = if cmd.is_empty() { "\x1b[2m—\x1b[0m".to_string() } else { format!("\x1b[32m▶ {cmd}\x1b[0m") };
        let mark = if win["active"] == true { "*" } else { " " };
        let num = numbered_from.map(|n| format!("{:>3}) ", n + k)).unwrap_or_default();
        let name = win["name"].as_str().unwrap_or("");
        let pad = " ".repeat(w.saturating_sub(name.chars().count()));
        println!("  {num}{mark}{}: {name}{pad}  {cmd}  \x1b[2m{}\x1b[0m", win["index"], short_path(win["cwd"].as_str().unwrap_or("")));
    }
}

pub fn cmd_kill(name: &str) -> i32 {
    if !alive() {
        return fail("сервер tab не запущен");
    }
    match request(json!({"op": "kill", "name": name})) {
        Ok(_) => {
            println!("Сессия «{name}» закрыта.");
            0
        }
        Err(e) => fail(e),
    }
}

/// «web» или «web:2» → папка окна (по умолчанию активное окно сессии).
fn window_dir(spec: &str) -> Result<(String, PathBuf), String> {
    let (name, idx) = match spec.rsplit_once(':') {
        Some((n, i)) => (n, Some(i.parse::<u64>().map_err(|_| format!("номер окна «{i}» — не число"))?)),
        None => (spec, None),
    };
    ensure_server()?;
    let list = request(json!({"op": "list"}))?;
    let s = list["sessions"].as_array().and_then(|a| a.iter().find(|s| s["name"] == name).cloned())
        .ok_or_else(|| format!("сессии «{name}» нет"))?;
    let wins = s["windows"].as_array().cloned().unwrap_or_default();
    let w = match idx {
        Some(i) => wins.iter().find(|w| w["index"] == i),
        None => wins.iter().find(|w| w["active"] == true),
    }.ok_or_else(|| format!("в сессии «{name}» нет окна {}", idx.unwrap_or(0)))?;
    Ok((format!("{name}:{}", w["index"]), PathBuf::from(w["dir"].as_str().unwrap_or(""))))
}

pub fn cmd_log(spec: &str) -> i32 {
    match window_dir(spec) {
        Ok((title, dir)) => {
            if isatty(1) {
                view_log(&dir, &title);
            } else {
                for p in log_files(&dir) {
                    if let Ok(mut f) = File::open(p) {
                        let _ = io::copy(&mut f, &mut io::stdout());
                    }
                }
            }
            0
        }
        Err(e) => fail(e),
    }
}

pub fn cmd_save(spec: &str, file: &str) -> i32 {
    match window_dir(spec).and_then(|(_, dir)| save_log(&dir, file)) {
        Ok(msg) => {
            println!("{msg}");
            0
        }
        Err(e) => fail(e),
    }
}

pub fn cmd_install() -> i32 {
    if !has_systemd() {
        return fail("на этом сервере нет systemd — автозапуск после перезагрузки настроить не получится");
    }
    let root = is_root();
    let user = std::env::var("USER").or_else(|_| std::env::var("LOGNAME")).unwrap_or_else(|_| "root".into());
    let mut env = format!("Environment=HOME={} USER={user} LOGNAME={user}", home());
    if let Ok(t) = std::env::var("TAB_HOME") {
        env += &format!(" TAB_HOME={t}");
    }
    let unit = format!(
        "[Unit]\nDescription=tab — сессии и окна, которые переживают перезагрузку\n{}\n[Service]\nExecStart={} server\n{env}\nKillMode=mixed\nTimeoutStopSec=20\nRestart=on-failure\n\n[Install]\nWantedBy={}\n",
        if root { "After=network-online.target\nWants=network-online.target\n" } else { "" },
        exe(),
        if root { "multi-user.target" } else { "default.target" },
    );
    if let Some(d) = unit_path().parent() {
        let _ = fs::create_dir_all(d);
    }
    if let Err(e) = fs::write(unit_path(), unit) {
        return fail(format!("не удалось записать {}: {e}", unit_path().display()));
    }
    if alive() {
        // Сервер был запущен вручную — передаём его systemd. Сессии и команды поднимутся заново.
        let _ = request(json!({"op": "quit"}));
        for _ in 0..100 {
            if !alive() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    let _ = systemctl(&["daemon-reload"]);
    if let Err(e) = systemctl(&["enable", "--now", "tab.service"]) {
        return fail(format!("systemctl: {e}"));
    }
    if !root {
        let ok = Command::new("loginctl").args(["enable-linger", &user]).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        if !ok {
            println!("Чтобы сессии поднимались сразу после загрузки, а не после вашего входа, выполните:\n  sudo loginctl enable-linger {user}");
        }
    }
    println!("Автозапуск включён: после перезагрузки сессии, окна и работавшие команды восстановятся сами.");
    println!("Программа запускается из {} — не перемещайте файл (или выполните tab install снова).", exe());
    0
}

pub fn cmd_uninstall() -> i32 {
    if unit_path().exists() {
        let _ = systemctl(&["disable", "--now", "tab.service"]);
        let _ = fs::remove_file(unit_path());
        let _ = systemctl(&["daemon-reload"]);
    }
    println!("Автозапуск выключен. Сервер остановлен; список сессий сохранён и поднимется при следующем запуске tab.");
    0
}

// ───────────────────────── логи ─────────────────────────

fn log_files(dir: &Path) -> Vec<PathBuf> {
    ["log.1", "log"].iter().map(|f| dir.join(f)).filter(|p| p.exists()).collect()
}

fn less_escape(s: &str) -> String {
    s.chars().flat_map(|c| if "?:.%\\".contains(c) { vec!['\\', c] } else { vec![c] }).collect()
}

/// Открыть лог в less: сразу в конце, поиск, слежение. Работают и русские клавиши.
fn view_log(dir: &Path, title: &str) {
    let log = dir.join("log");
    let Some(less) = which("less") else {
        eprintln!("tab: не найден less. Лог лежит в {}", log.display());
        return;
    };
    let keys = base().join("lesskey");
    let _ = fs::write(&keys, "#command\nй quit\nЙ quit\nт repeat-search\nТ reverse-search\n. forw-search\n, back-search\n\
         А forw-forever\nп goto-line\nП goto-end\n\\e\\e quit\n");
    let prompt = format!("{}  / поиск  n N дальше назад  F следить  q выход  %pb\\%",
        less_escape(&format!("лог {title}")));
    let mut c = Command::new(&less);
    let ver = Command::new(&less).arg("-V").output().map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
    if ver.split_whitespace().nth(1).and_then(|v| v.parse::<u32>().ok()).is_some_and(|v| v >= 582) {
        c.arg(format!("--lesskey-src={}", keys.display()));
    }
    let _ = c.args(["-R", "-i", "+G", &format!("-Ps{prompt}")]).arg(&log).status();
}

fn which(cmd: &str) -> Option<PathBuf> {
    std::env::var("PATH").ok()?.split(':').map(|d| Path::new(d).join(cmd)).find(|p| p.is_file())
}

fn save_log(dir: &Path, file: &str) -> Result<String, String> {
    let file = file.trim();
    let path = match file.strip_prefix("~/") {
        Some(rest) => Path::new(&home()).join(rest),
        None => PathBuf::from(file),
    };
    let path = if path.is_absolute() { path } else { Path::new(&cwd()).join(path) };
    let mut out = File::create(&path).map_err(|e| format!("не удалось создать {}: {e}", path.display()))?;
    for p in log_files(dir) {
        let mut f = File::open(p).map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = f.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            out.write_all(&strip_sgr(&buf[..n])).map_err(|e| e.to_string())?;
        }
    }
    let mb = out.metadata().map(|m| m.len()).unwrap_or(0) as f64 / 1048576.0;
    Ok(format!("Сохранено: {} ({mb:.1} МБ)", path.display()))
}

// ───────────────────────── подключение ─────────────────────────

enum End {
    Detach,
    Closed(String),
    Switch(String, Option<usize>),
    Lost,
}

fn run(mut name: String, op: &str) -> i32 {
    let mut op = op;
    let mut window = None;
    loop {
        match attach_once(&name, op, window) {
            Ok(End::Detach) => {
                println!("Отключились от «{name}». Окна работают дальше. Вернуться: tab attach {name}");
                return 0;
            }
            Ok(End::Closed(msg)) => {
                println!("{msg}");
                return 0;
            }
            Ok(End::Switch(n, w)) => {
                name = n;
                window = w;
                op = "attach";
            }
            Ok(End::Lost) => return fail("связь с сервером потеряна"),
            Err(e) => return fail(e),
        }
    }
}

struct RawMode {
    orig: libc::termios,
}

impl RawMode {
    fn enter() -> io::Result<Self> {
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(0, &mut orig) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let r = RawMode { orig };
        r.raw();
        Ok(r)
    }
    fn raw(&self) {
        let mut t = self.orig;
        unsafe {
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(0, libc::TCSADRAIN, &t);
        }
    }
    fn cooked(&self) {
        unsafe { libc::tcsetattr(0, libc::TCSADRAIN, &self.orig) };
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        self.cooked();
        let (rows, _) = term_size();
        write_fd(1, format!("{TERM_RESET}\x1b[{rows};1H\r\n").as_bytes());
    }
}

#[derive(Default)]
struct State {
    hold: bool,     // внизу показана наша строка — вывод окна временно не рисуем
    dirty: bool,    // пока держали, пришёл вывод — нужна полная перерисовка
    msg: bool,      // строка внизу — это временное сообщение
    status: Value,
    end: Option<End>,
}

struct Ctx {
    st: Arc<Mutex<State>>,
    wr: Arc<Mutex<UnixStream>>,
    raw: RawMode,
}

fn lk(st: &Arc<Mutex<State>>) -> MutexGuard<'_, State> {
    st.lock().unwrap_or_else(|e| e.into_inner())
}

fn send(wr: &Arc<Mutex<UnixStream>>, kind: u8, data: &[u8]) {
    let _ = wr.lock().unwrap_or_else(|e| e.into_inner()).write_all(&frame(kind, data));
}

fn ctrl(wr: &Arc<Mutex<UnixStream>>, v: Value) {
    send(wr, CTRL, v.to_string().as_bytes());
}

fn fit(text: &str, cols: usize) -> String {
    let mut s: String = text.chars().take(cols).collect();
    let n = s.chars().count();
    s.extend(std::iter::repeat_n(' ', cols - n));
    s
}

fn draw_bar(text: &str) {
    let (rows, cols) = term_size();
    write_fd(1, format!("\x1b7\x1b[{rows};1H\x1b[0m\x1b[2K\x1b[7m{}\x1b[0m\x1b8", fit(text, cols as usize)).as_bytes());
}

/// Убрать строку внизу и вернуть то, что было под ней.
fn end_bar(cx: &Ctx) {
    let dirty = {
        let mut s = lk(&cx.st);
        s.hold = false;
        s.msg = false;
        std::mem::take(&mut s.dirty)
    };
    if dirty {
        ctrl(&cx.wr, json!({"op": "redraw"}));
    } else {
        ctrl(&cx.wr, json!({"op": "redraw_row", "row": term_size().0 - 1}));
    }
}

/// Действие, после которого сервер сам перерисует экран (переключение, новое окно).
fn server_action(cx: &Ctx, v: Value) {
    {
        let mut s = lk(&cx.st);
        s.hold = false;
        s.msg = false;
        s.dirty = false;
    }
    ctrl(&cx.wr, v);
}

fn windows_line(status: &Value) -> String {
    let wins = status["windows"].as_array().cloned().unwrap_or_default();
    wins.iter().map(|w| format!("{}:{}{}", w["index"], w["name"].as_str().unwrap_or(""), if w["active"] == true { "*" } else { "" }))
        .collect::<Vec<_>>().join(" ")
}

fn active_window(status: &Value) -> Value {
    status["windows"].as_array().and_then(|a| a.iter().find(|w| w["active"] == true).cloned()).unwrap_or_default()
}

fn read_stdin(buf: &mut [u8]) -> usize {
    loop {
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return n.max(0) as usize;
    }
}

/// Ввод строки в нижней строке (переименование, имя файла). Esc или Ctrl+C — отмена.
fn bar_input(prompt: &str, init: &str) -> Option<String> {
    let mut text = init.to_string();
    let mut buf = [0u8; 256];
    loop {
        draw_bar(&format!(" {prompt}{text}█"));
        let n = read_stdin(&mut buf);
        if n == 0 {
            return None;
        }
        let d = &buf[..n];
        if d[0] == 0x1b {
            if n == 1 {
                return None;
            }
            continue; // стрелки и т.п. — игнорируем
        }
        for ch in String::from_utf8_lossy(d).chars() {
            match ch {
                '\r' | '\n' => return Some(text),
                '\u{3}' => return None,
                '\u{7f}' | '\u{8}' => {
                    text.pop();
                }
                '\u{15}' => text.clear(), // Ctrl+U
                c if c.is_control() => {}
                c => text.push(c),
            }
        }
    }
}

fn bar_confirm(prompt: &str) -> bool {
    draw_bar(&format!(" {prompt} (y — да, любая другая клавиша — нет)"));
    let mut buf = [0u8; 16];
    let n = read_stdin(&mut buf);
    matches!(String::from_utf8_lossy(&buf[..n]).chars().next(), Some('y' | 'Y' | 'н' | 'Н'))
}

/// Выйти из сырого режима и остановить вывод (для less, списка окон), потом вернуться.
fn suspended<T>(cx: &Ctx, f: impl FnOnce() -> T) -> T {
    ctrl(&cx.wr, json!({"op": "pause"}));
    lk(&cx.st).hold = true;
    write_fd(1, b"\x1b[0m");
    cx.raw.cooked();
    let r = f();
    cx.raw.raw();
    {
        let mut s = lk(&cx.st);
        s.hold = false;
        s.msg = false;
        s.dirty = false;
    }
    ctrl(&cx.wr, json!({"op": "resume"}));
    r
}

fn picker(current: &str) -> Option<(String, usize)> {
    write_fd(1, b"\x1b[?1049h\x1b[H\x1b[2J");
    let res = (|| {
        let list = match request(json!({"op": "list"})) {
            Ok(v) => v,
            Err(e) => {
                println!("tab: {e}");
                return None;
            }
        };
        let mut items = Vec::new();
        println!("Сессии и окна:\n");
        for s in list["sessions"].as_array().cloned().unwrap_or_default() {
            let name = s["name"].as_str().unwrap_or("").to_string();
            let here = if name == current { "  \x1b[2m(текущая)\x1b[0m" } else { "" };
            println!("\x1b[1m{name}\x1b[0m{here}");
            print_windows(&s, Some(items.len() + 1));
            for w in s["windows"].as_array().cloned().unwrap_or_default() {
                items.push((name.clone(), w["index"].as_u64().unwrap_or(0) as usize));
            }
        }
        print!("\nНомер (Enter — назад): ");
        let _ = io::stdout().flush();
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line).ok()?;
        let k: usize = line.trim().parse().ok()?;
        items.get(k.checked_sub(1)?).cloned()
    })();
    write_fd(1, b"\x1b[?1049l");
    res
}

fn neighbor_session(current: &str, step: isize) -> Option<String> {
    let list = request(json!({"op": "list"})).ok()?;
    let names: Vec<String> = list["sessions"].as_array()?.iter().filter_map(|s| s["name"].as_str().map(String::from)).collect();
    let i = names.iter().position(|n| n == current)? as isize;
    let j = (i + step).rem_euclid(names.len() as isize) as usize;
    (names[j] != current).then(|| names[j].clone())
}

const HELP_BAR: &str = "c новое  n p след пред  0-9  l прошлое  , имя  x закрыть  [ лог  ] сохранить  w список  ( ) сессии  $ имя сессии  d отключиться";

/// Клавиша после Ctrl+X. Буквы работают и в русской раскладке (те же физические клавиши).
fn on_key(cx: &Ctx, key: Option<char>, session: &str) -> Option<End> {
    let status = lk(&cx.st).status.clone();
    let win = active_window(&status);
    let Some(k) = key else {
        end_bar(cx);
        return None;
    };
    match k {
        'c' | 'с' => server_action(cx, json!({"op": "new_window"})),
        'n' | 'т' => server_action(cx, json!({"op": "next"})),
        'p' | 'з' => server_action(cx, json!({"op": "prev"})),
        'l' | 'д' => server_action(cx, json!({"op": "last"})),
        '0'..='9' => server_action(cx, json!({"op": "select", "index": k.to_digit(10)})),
        ',' | 'б' => {
            let cur = win["name"].as_str().unwrap_or("").to_string();
            if let Some(n) = bar_input("Имя окна (пусто — по запущенной программе): ", &cur) {
                ctrl(&cx.wr, json!({"op": "rename_window", "name": n}));
            }
            end_bar(cx);
        }
        '$' | ';' => {
            if let Some(n) = bar_input("Имя сессии: ", session) {
                ctrl(&cx.wr, json!({"op": "rename_session", "name": n}));
            }
            end_bar(cx);
        }
        'x' | 'ч' | '&' | '?' => {
            if bar_confirm(&format!("Закрыть окно {}:{}?", win["index"], win["name"].as_str().unwrap_or(""))) {
                ctrl(&cx.wr, json!({"op": "kill_window"}));
            }
            end_bar(cx);
        }
        '[' | 'х' => {
            let dir = PathBuf::from(win["dir"].as_str().unwrap_or(""));
            let title = format!("{session}:{}", win["index"]);
            suspended(cx, || view_log(&dir, &title));
        }
        ']' | 'ъ' => {
            let dir = PathBuf::from(win["dir"].as_str().unwrap_or(""));
            let def = format!("{session}-{}-{}.log", win["index"], now("%Y%m%d-%H%M"));
            if let Some(f) = bar_input("Сохранить лог в файл: ", &def) {
                let msg = save_log(&dir, &f).unwrap_or_else(|e| format!("Ошибка: {e}"));
                draw_bar(&format!(" {msg}"));
                thread::sleep(Duration::from_millis(1800));
            }
            end_bar(cx);
        }
        'w' | 'ц' | 's' | 'ы' => match suspended(cx, || picker(session)) {
            Some((s, i)) if s == session => server_action(cx, json!({"op": "select", "index": i})),
            Some((s, i)) => return Some(End::Switch(s, Some(i))),
            None => {}
        },
        '(' | ')' => match neighbor_session(session, if k == '(' { -1 } else { 1 }) {
            Some(s) => return Some(End::Switch(s, None)),
            None => {
                draw_bar(" Других сессий нет");
                thread::sleep(Duration::from_millis(1200));
                end_bar(cx);
            }
        },
        'd' | 'в' => return Some(End::Detach),
        '\u{18}' => {
            end_bar(cx);
            send(&cx.wr, INPUT, &[PREFIX]); // Ctrl+X дважды — отправить Ctrl+X программе
        }
        _ => end_bar(cx),
    }
    None
}

fn decode_key(d: &[u8]) -> (Option<char>, usize) {
    if d[0] == 0x1b {
        return (None, d.len()); // Esc или стрелка — отмена
    }
    let len = match d[0] {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
    .min(d.len());
    (std::str::from_utf8(&d[..len]).ok().and_then(|s| s.chars().next()), len)
}

fn attach_once(name: &str, op: &str, window: Option<usize>) -> Result<End, String> {
    let (rows, cols) = term_size();
    let stream = connect().map_err(|_| "сервер tab не запущен".to_string())?;
    let mut rd = stream.try_clone().map_err(|e| e.to_string())?;
    let wr = Arc::new(Mutex::new(stream));
    let mut req = json!({"op": op, "name": name, "rows": rows, "cols": cols, "cwd": cwd()});
    if let Some(w) = window {
        req["window"] = json!(w);
    }
    send(&wr, JSON, req.to_string().as_bytes());
    let (_, data) = read_frame(&mut rd).map_err(|e| e.to_string())?;
    let rep: Value = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
    if let Some(e) = rep["error"].as_str() {
        return Err(e.to_string());
    }

    if op == "new" {
        write_fd(1, format!("\x1b[2m── сессия «{name}» · управление: Ctrl+X (подсказка появится внизу) · d — отключиться ──\x1b[0m\r\n").as_bytes());
    }
    let raw = RawMode::enter().map_err(|e| e.to_string())?;
    let st = Arc::new(Mutex::new(State::default()));
    let mut fds = [0i32; 2];
    unsafe { libc::pipe(fds.as_mut_ptr()) };
    let (pipe_r, pipe_w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };

    {
        let (st, wr2) = (st.clone(), wr.clone());
        thread::spawn(move || {
            loop {
                match read_frame(&mut rd) {
                    Ok((OUT, d)) => {
                        let mut s = lk(&st);
                        if s.hold {
                            s.dirty = true;
                        } else {
                            write_fd(1, &d);
                        }
                    }
                    Ok((STATUS, d)) => lk(&st).status = serde_json::from_slice(&d).unwrap_or_default(),
                    Ok((MSG, d)) => {
                        let mut s = lk(&st);
                        if !s.hold {
                            s.hold = true;
                            s.msg = true;
                            draw_bar(&format!(" {}", String::from_utf8_lossy(&d)));
                            let (st, wr) = (st.clone(), wr2.clone());
                            thread::spawn(move || {
                                thread::sleep(Duration::from_secs(2));
                                let dirty = {
                                    let mut s = lk(&st);
                                    if !s.msg {
                                        return;
                                    }
                                    s.hold = false;
                                    s.msg = false;
                                    std::mem::take(&mut s.dirty)
                                };
                                let v = if dirty { json!({"op": "redraw"}) } else { json!({"op": "redraw_row", "row": term_size().0 - 1}) };
                                ctrl(&wr, v);
                            });
                        }
                    }
                    Ok((EXIT, d)) => {
                        lk(&st).end = Some(End::Closed(String::from_utf8_lossy(&d).into_owned()));
                        break;
                    }
                    Ok(_) => {}
                    Err(_) => {
                        let mut s = lk(&st);
                        if s.end.is_none() {
                            s.end = Some(End::Lost);
                        }
                        break;
                    }
                }
            }
            write_fd(pipe_w.as_raw_fd(), b"x");
            drop(pipe_w);
        });
    }
    let mut signals = signal_hook::iterator::Signals::new([libc::SIGWINCH]).map_err(|e| e.to_string())?;
    let sig_handle = signals.handle();
    {
        let wr = wr.clone();
        thread::spawn(move || {
            for _ in signals.forever() {
                let (r, c) = term_size();
                send(&wr, RESIZE, json!([r, c]).to_string().as_bytes());
            }
        });
    }

    let cx = Ctx { st, wr, raw };
    let end = input_loop(&cx, pipe_r.as_raw_fd(), name);
    sig_handle.close();
    let _ = cx.wr.lock().unwrap_or_else(|e| e.into_inner()).shutdown(std::net::Shutdown::Both);
    Ok(end)
}

fn input_loop(cx: &Ctx, pipe_r: i32, name: &str) -> End {
    let mut buf = [0u8; 8192];
    let mut prefix = false;
    loop {
        let mut pfd = [libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: pipe_r, events: libc::POLLIN, revents: 0 }];
        if unsafe { libc::poll(pfd.as_mut_ptr(), 2, -1) } < 0 {
            continue;
        }
        if pfd[1].revents != 0 {
            return lk(&cx.st).end.take().unwrap_or(End::Lost);
        }
        let n = read_stdin(&mut buf);
        if n == 0 {
            return End::Detach; // терминал закрыли — просто отключаемся
        }
        let data = &buf[..n];
        let mut i = 0;
        while i < n {
            if prefix {
                prefix = false;
                let (key, len) = decode_key(&data[i..]);
                i += len;
                // сессию могли переименовать — берём актуальное имя
                let cur = lk(&cx.st).status["name"].as_str().unwrap_or(name).to_string();
                if let Some(end) = on_key(cx, key, &cur) {
                    return end;
                }
                continue;
            }
            match data[i..].iter().position(|&b| b == PREFIX) {
                None => {
                    send(&cx.wr, INPUT, &data[i..]);
                    break;
                }
                Some(p) => {
                    if p > 0 {
                        send(&cx.wr, INPUT, &data[i..i + p]);
                    }
                    i += p + 1;
                    prefix = true;
                    let mut s = lk(&cx.st);
                    s.hold = true;
                    s.msg = false;
                    s.dirty = false;
                    let session = s.status["name"].as_str().unwrap_or(name).to_string();
                    draw_bar(&format!(" {session} │ {} │ {HELP_BAR}", windows_line(&s.status)));
                }
            }
        }
    }
}

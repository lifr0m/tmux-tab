use std::fs;
use std::path::{Path, PathBuf};

pub fn home() -> String {
    std::env::var("HOME").unwrap_or_else(|_| "/".into())
}

pub fn base() -> PathBuf {
    match std::env::var("TAB_HOME") {
        Ok(p) if !p.is_empty() => PathBuf::from(p),
        _ => Path::new(&home()).join(".local/share/tab"),
    }
}

pub fn sock() -> PathBuf {
    base().join("tab.sock")
}
pub fn state_file() -> PathBuf {
    base().join("state.json")
}
pub fn windows_dir() -> PathBuf {
    base().join("windows")
}
pub fn rcfile() -> PathBuf {
    base().join("bashrc")
}

/// Имя сессии: буквы (в т.ч. русские), цифры, «-», «_», «.»; до 40 символов.
pub fn valid_name(s: &str) -> bool {
    let n = s.chars().count();
    (1..=40).contains(&n) && s.chars().all(|c| c.is_alphanumeric() || "-_.".contains(c))
}

pub fn read_text(p: &Path) -> String {
    fs::read(p).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

pub fn short_path(p: &str) -> String {
    let h = home();
    if h != "/" && (p == h || p.starts_with(&format!("{h}/"))) {
        format!("~{}", &p[h.len()..])
    } else {
        p.to_string()
    }
}

/// Все процессы сессии терминала (шелл окна и всё, что в нём запущено).
pub fn session_pids(sid: i32) -> Vec<i32> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/proc") else { return out };
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else { continue };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
        let Some(close) = stat.rfind(')') else { continue };
        // после «)»: state ppid pgrp session
        if stat[close + 1..].split_whitespace().nth(3).and_then(|s| s.parse::<i32>().ok()) == Some(sid) {
            out.push(pid);
        }
    }
    out
}

pub fn signal_session(sid: i32, sig: i32) {
    let mut pids = session_pids(sid);
    if pids.is_empty() {
        pids.push(sid);
    }
    for p in pids {
        unsafe { libc::kill(p, sig) };
    }
}

/// Записать всё в fd (stdout), не обращая внимания на EINTR/EAGAIN.
pub fn write_fd(fd: i32, mut data: &[u8]) {
    while !data.is_empty() {
        let n = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                }
                _ => return,
            }
        }
        data = &data[n as usize..];
    }
}

pub fn now(fmt: &str) -> String {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        let mut buf = [0u8; 64];
        let f = std::ffi::CString::new(fmt).unwrap();
        let n = libc::strftime(buf.as_mut_ptr().cast(), buf.len(), f.as_ptr(), &tm);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }
}

pub fn term_size() -> (u16, u16) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_row > 0 && ws.ws_col > 0 {
        (ws.ws_row, ws.ws_col)
    } else {
        (40, 160)
    }
}

pub fn isatty(fd: i32) -> bool {
    unsafe { libc::isatty(fd) == 1 }
}

/// Хук для bash: запоминает команду, которая сейчас работает, и текущую папку.
/// Команда стирается, как только снова появилось приглашение (команда завершилась или её прервали
/// через Ctrl+C), поэтому после перезагрузки перезапускается только то, что работало в момент выключения.
pub const BASHRC: &str = r#"# Создано программой tab, перезаписывается при запуске сервера.
[ -f /etc/profile ] && . /etc/profile
if [ -f ~/.bash_profile ]; then . ~/.bash_profile
elif [ -f ~/.bash_login ]; then . ~/.bash_login
elif [ -f ~/.profile ]; then . ~/.profile
elif [ -f ~/.bashrc ]; then . ~/.bashrc; fi

HISTCONTROL=${HISTCONTROL//ignoreboth/ignoredups}
HISTCONTROL=${HISTCONTROL//ignorespace/}
unset HISTIGNORE
__tab_ready=
__tab_preexec() {
  [ -n "$__tab_ready" ] && [ -z "$COMP_LINE" ] || return 0
  __tab_ready=
  local c
  c=$(HISTTIMEFORMAT= builtin history 1)
  if [[ $c =~ ^[[:space:]]*[0-9]+\*?[[:space:]]+(.*)$ ]]; then c=${BASH_REMATCH[1]}; else c=$BASH_COMMAND; fi
  printf '%s' "$c" > "$TAB_STATE_DIR/cmd"
}
__tab_precmd() {
  printf '%s' "$PWD" > "$TAB_STATE_DIR/cwd"
  : > "$TAB_STATE_DIR/cmd"
  __tab_ready=1
}
if declare -p preexec_functions >/dev/null 2>&1; then
  __tab_bp() { printf '%s' "$1" > "$TAB_STATE_DIR/cmd"; }
  preexec_functions+=(__tab_bp); precmd_functions+=(__tab_precmd)
else
  if [[ "$(declare -p PROMPT_COMMAND 2>/dev/null)" == "declare -a"* ]]; then PROMPT_COMMAND+=(__tab_precmd)
  else PROMPT_COMMAND="${PROMPT_COMMAND:+$PROMPT_COMMAND$'\n'}__tab_precmd"; fi
  trap '__tab_preexec' DEBUG
fi
"#;

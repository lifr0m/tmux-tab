//! Лог окна на диске: обычный текст без служебных escape-кодов (цвета остаются),
//! прогресс-бары схлопываются до последнего состояния строки.
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

const LOG_MAX: u64 = 256 << 20; // после этого лог переезжает в log.1

pub struct LogWriter {
    path: PathBuf,
    f: File,
    pend: Vec<u8>,
    size: u64,
}

impl LogWriter {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let f = OpenOptions::new().create(true).append(true).open(path)?;
        let size = f.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self { path: path.to_path_buf(), f, pend: Vec::new(), size })
    }

    pub fn feed(&mut self, data: &[u8]) {
        self.pend.extend_from_slice(data);
        if let Some(last) = self.pend.iter().rposition(|&b| b == b'\n') {
            let rest = self.pend.split_off(last + 1);
            let done = std::mem::replace(&mut self.pend, rest);
            let mut out = Vec::with_capacity(done.len());
            for line in done[..done.len() - 1].split(|&b| b == b'\n') {
                out.extend(clean_line(line));
                out.push(b'\n');
            }
            self.put(&out);
        } else if self.pend.len() > 65536 {
            if let Some(p) = self.pend.iter().rposition(|&b| b == b'\r') {
                self.pend.drain(..=p);
            }
            if self.pend.len() > 65536 {
                let mut l = clean_line(&self.pend);
                l.push(b'\n');
                self.put(&l);
                self.pend.clear();
            }
        }
    }

    fn put(&mut self, data: &[u8]) {
        let _ = self.f.write_all(data);
        self.size += data.len() as u64;
        if self.size > LOG_MAX {
            let _ = fs::rename(&self.path, self.path.with_extension("1"));
            if let Ok(f) = OpenOptions::new().create(true).append(true).open(&self.path) {
                self.f = f;
                self.size = 0;
            }
        }
    }

    pub fn finish(&mut self) {
        if !self.pend.is_empty() {
            let mut l = clean_line(&std::mem::take(&mut self.pend));
            l.push(b'\n');
            self.put(&l);
        }
    }
}

pub fn clean_line(line: &[u8]) -> Vec<u8> {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut out = Vec::with_capacity(line.len());
    let mut i = 0;
    while i < line.len() {
        match line[i] {
            0x1b => {
                i = skip_escape(line, i, &mut out);
                continue;
            }
            b'\r' => out.clear(), // возврат каретки: строку перерисовали заново
            0x08 => {
                // backspace: убрать последний символ (UTF-8)
                while let Some(b) = out.pop() {
                    if b & 0xC0 != 0x80 {
                        break;
                    }
                }
            }
            b'\t' => out.push(b'\t'),
            0..=0x1f | 0x7f => {}
            b => out.push(b),
        }
        i += 1;
    }
    out
}

/// Пропустить escape-последовательность, начинающуюся в `i`; цветовые (SGR) — сохранить.
fn skip_escape(l: &[u8], i: usize, out: &mut Vec<u8>) -> usize {
    let n = l.len();
    let mut j = i + 1;
    if j >= n {
        return n;
    }
    match l[j] {
        b'[' => {
            j += 1;
            let ps = j;
            while j < n && (0x30..=0x3f).contains(&l[j]) {
                j += 1;
            }
            let pe = j;
            while j < n && (0x20..=0x2f).contains(&l[j]) {
                j += 1;
            }
            if j < n {
                let fin = l[j];
                j += 1;
                if fin == b'm' && pe == j - 1 && l[ps..pe].iter().all(|c| c.is_ascii_digit() || *c == b';' || *c == b':') {
                    out.extend_from_slice(&l[i..j]);
                }
            }
            j
        }
        b']' | b'P' | b'X' | b'^' | b'_' => {
            j += 1;
            while j < n {
                if l[j] == 7 {
                    return j + 1;
                }
                if l[j] == 0x1b {
                    return (j + 2).min(n);
                }
                j += 1;
            }
            n
        }
        b'(' | b')' | b'*' | b'+' => (j + 2).min(n),
        _ => {
            while j < n && (0x20..=0x2f).contains(&l[j]) {
                j += 1;
            }
            (j + 1).min(n)
        }
    }
}

/// Убрать цветовые коды — для сохранения лога в файл.
pub fn strip_sgr(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i] == 0x1b && data.get(i + 1) == Some(&b'[') {
            let mut j = i + 2;
            while j < data.len() && (data[j].is_ascii_digit() || data[j] == b';' || data[j] == b':') {
                j += 1;
            }
            if data.get(j) == Some(&b'm') {
                i = j + 1;
                continue;
            }
        }
        out.push(data[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cleans() {
        assert_eq!(clean_line(b"\x1b]0;title\x07$ ls\x1b[K\r"), b"$ ls");
        assert_eq!(clean_line(b"10%\r50%\r100%"), b"100%");
        assert_eq!(clean_line(b"\x1b[32mok\x1b[0m"), b"\x1b[32mok\x1b[0m");
        assert_eq!(clean_line(b"\x1b[?2004habc\x08d"), b"abd");
        assert_eq!(strip_sgr(b"\x1b[1;31mred\x1b[0m"), b"red");
    }
}

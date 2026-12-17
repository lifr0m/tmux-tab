//! Протокол между клиентом и сервером: [тип: 1 байт][длина: 4 байта BE][данные].
use serde_json::Value;
use std::io::{self, Read};

pub const JSON: u8 = b'J'; // запрос/ответ в JSON
pub const OUT: u8 = b'O'; // вывод окна → клиент
pub const STATUS: u8 = b'S'; // состояние сессии (окна, активное) → клиент
pub const EXIT: u8 = b'X'; // сессия закрыта / сервер остановлен → клиент
pub const MSG: u8 = b'M'; // короткое сообщение для строки внизу → клиент
pub const INPUT: u8 = b'I'; // ввод клавиатуры → сервер
pub const RESIZE: u8 = b'R'; // новый размер терминала → сервер
pub const CTRL: u8 = b'C'; // команда (новое окно, переключение…) → сервер

pub fn frame(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + data.len());
    v.push(kind);
    v.extend_from_slice(&(data.len() as u32).to_be_bytes());
    v.extend_from_slice(data);
    v
}

pub fn json_frame(kind: u8, v: &Value) -> Vec<u8> {
    frame(kind, v.to_string().as_bytes())
}

pub fn read_frame(r: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut h = [0u8; 5];
    r.read_exact(&mut h)?;
    let n = u32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize;
    if n > 64 << 20 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "слишком большой кадр"));
    }
    let mut data = vec![0u8; n];
    r.read_exact(&mut data)?;
    Ok((h[0], data))
}

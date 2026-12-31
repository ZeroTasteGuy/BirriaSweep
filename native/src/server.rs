//! One port for both jobs: plain HTTP requests get the page's files, a WebSocket upgrade gets the
//! stick. Only one page uses the stick at a time; a new one replaces the old.

use crate::log::log;
use crate::session::{Config, Session, Sink};
use crate::stick::{lock, Stick};
use crate::sys::{stopping, SHUTDOWN};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_HEADER: usize = 65536;
const MAX_MESSAGE: u64 = 1 << 20;

pub struct Server {
    pub stick: &'static Stick,
    pub config: Config,
    pub ui: Option<PathBuf>,
    pub origins: Vec<String>,
    current: Mutex<Option<(Arc<WebSocket>, Arc<Session>)>>,
}

impl Server {
    pub fn new(stick: &'static Stick, config: Config, ui: Option<PathBuf>, origins: Vec<String>) -> Arc<Self> {
        let origins = origins.iter().map(|o| o.trim_end_matches('/').to_owned()).collect();
        Arc::new(Server { stick, config, ui, origins, current: Mutex::new(None) })
    }

    /// Accept connections until shutdown, then end the running session.
    pub fn serve(self: &Arc<Self>, listener: TcpListener) -> io::Result<()> {
        listener.set_nonblocking(true)?;
        while !stopping() {
            match listener.accept() {
                Ok((stream, _)) => {
                    let server = self.clone();
                    let _ = std::thread::Builder::new().name("client".into()).spawn(move || {
                        let _ = server.handle(stream); // an error means the client left
                    });
                }
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        self.replace(None);
        Ok(())
    }

    /// Close the old session, wait for it to let go of the stick, and start the new one.
    fn replace(&self, next: Option<(Arc<WebSocket>, Arc<Session>)>) {
        let mut current = lock(&self.current);
        if let Some((ws, session)) = current.take() {
            ws.close();
            // Two sessions must never drive the stick together, and a restart of the stream that
            // is under way takes some seconds. At the end nobody follows, so don't wait.
            for _ in 0..3000 {
                if session.has_ended() || stopping() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        if stopping() {
            return;
        }
        if let Some((_, session)) = &next {
            let session = session.clone();
            let _ = std::thread::Builder::new().name("sweep".into()).spawn(move || session.run());
        }
        *current = next;
    }

    /// Pages on this computer always; other sites only when listed with --allow-origin. Without
    /// this check any website open in the browser could drive the stick.
    fn origin_allowed(&self, origin: Option<&str>) -> bool {
        let Some(origin) = origin.filter(|o| !o.is_empty()) else { return true }; // not a browser
        let host = origin.split_once("://").map_or("", |(_, rest)| rest);
        let host = if host.starts_with('[') {
            host.split_inclusive(']').next().unwrap_or("")
        } else {
            host.split([':', '/']).next().unwrap_or("")
        };
        ["127.0.0.1", "localhost", "[::1]"].contains(&host) || self.origins.iter().any(|o| o == origin.trim_end_matches('/'))
    }

    fn handle(&self, mut stream: TcpStream) -> io::Result<()> {
        stream.set_nonblocking(false)?; // inherited from the listener on Windows
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut data = Vec::new();
        let end = loop {
            if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                break end;
            }
            let mut chunk = [0; 4096];
            let n = stream.read(&mut chunk)?;
            if n == 0 || data.len() > MAX_HEADER {
                return Ok(());
            }
            data.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&data[..end]).into_owned();
        let mut lines = head.split("\r\n");
        let mut request = lines.next().unwrap_or("").split(' ');
        let (method, target) = (request.next().unwrap_or(""), request.next().unwrap_or("/"));
        let headers: Vec<(String, &str)> =
            lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_lowercase(), v.trim())).collect();
        let header = |name: &str| headers.iter().find(|(k, _)| k == name).map(|(_, v)| *v);
        let origin = header("origin");
        if let Some(key) = header("sec-websocket-key") {
            if !self.origin_allowed(origin) {
                log!("refused a connection from {} (see --allow-origin)", origin.unwrap_or("?"));
                return stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
            stream.set_read_timeout(None)?;
            stream.set_nodelay(true)?;
            stream.write_all(
                format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                    accept_key(key)
                )
                .as_bytes(),
            )?;
            self.session(stream, data[end + 4..].to_vec());
            return Ok(());
        }
        match method {
            "GET" | "HEAD" => self.send_file(&mut stream, target, method == "HEAD"),
            // A clean way to stop from a script; a hard kill can wedge the stick.
            "POST" if target == "/quit" && self.origin_allowed(origin) => {
                SHUTDOWN.store(true, Ordering::SeqCst);
                reply(&mut stream, "200 OK", "text/plain", b"stopping\n", false)
            }
            _ => reply(&mut stream, "405 Method Not Allowed", "text/plain", b"", false),
        }
    }

    fn session(&self, stream: TcpStream, early: Vec<u8>) {
        let Ok(reader) = stream.try_clone() else { return };
        let ws = Arc::new(WebSocket { stream, out: Mutex::default(), open: AtomicBool::new(true) });
        let session = Session::new(self.stick, self.config.clone(), ws.clone());
        self.replace(Some((ws.clone(), session.clone())));
        log!("page connected");
        let mut reader = io::Cursor::new(early).chain(reader);
        while let Ok(Some(text)) = ws.receive(&mut reader) {
            if let Err(e) = session.command(&text) {
                session.send_error(&e);
            }
        }
        ws.close();
        log!("page disconnected");
    }

    fn send_file(&self, stream: &mut TcpStream, target: &str, head_only: bool) -> io::Result<()> {
        let Some(ui) = &self.ui else {
            let text = b"BirriaSweep bridge is running. Open the BrowSDR page and choose \"Wi-Fi stick (BirriaSDR bridge)\".";
            return reply(stream, "200 OK", "text/plain; charset=utf-8", text, head_only);
        };
        let target = target.split(['?', '#']).next().unwrap_or("");
        // canonicalize resolves "..", so the prefix check keeps requests inside the page's folder.
        let file = ui.join(percent_decode(target).trim_start_matches(['/', '\\'])).canonicalize().map(|p| {
            if p.is_dir() { p.join("index.html") } else { p }
        });
        match file {
            Ok(path) if path.starts_with(ui) && path.is_file() => {
                reply(stream, "200 OK", content_type(&path), &std::fs::read(&path)?, head_only)
            }
            _ => reply(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", head_only),
        }
    }
}

fn reply(stream: &mut TcpStream, status: &str, kind: &str, body: &[u8], head_only: bool) -> io::Result<()> {
    // Cross-origin isolation, as BrowSDR's own server sends: it enables SharedArrayBuffer.
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\n\
         Cross-Origin-Opener-Policy: same-origin\r\nCross-Origin-Embedder-Policy: require-corp\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    if !head_only {
        stream.write_all(body)?;
    }
    stream.shutdown(Shutdown::Write)
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html",
        "js" | "mjs" => "text/javascript",
        "css" => "text/css",
        "wasm" => "application/wasm",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "mp3" => "audio/mpeg",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "txt" | "md" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let hex = |i: usize| bytes.get(i).and_then(|b| (*b as char).to_digit(16));
    let (mut out, mut i) = (Vec::new(), 0);
    while i < bytes.len() {
        match (bytes[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(a), Some(b)) => {
                out.push((a * 16 + b) as u8);
                i += 3;
            }
            (b, ..) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Just enough RFC 6455 for one local client.
pub struct WebSocket {
    stream: TcpStream,
    /// Reused frame buffer; its lock also keeps frames whole.
    out: Mutex<Vec<u8>>,
    open: AtomicBool,
}

impl WebSocket {
    fn send(&self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mut out = lock(&self.out);
        out.clear();
        out.push(0x80 | opcode);
        match payload.len() {
            n @ 0..=125 => out.push(n as u8),
            n @ 126..=65535 => {
                out.push(126);
                out.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                out.push(127);
                out.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        out.extend_from_slice(payload);
        (&self.stream).write_all(&out).inspect_err(|_| self.open.store(false, Ordering::Release))
    }

    /// Next text message, or None when the client says goodbye.
    fn receive(&self, reader: &mut impl Read) -> io::Result<Option<String>> {
        let mut message = Vec::new();
        loop {
            let mut head = [0; 2];
            reader.read_exact(&mut head)?;
            let length = match head[1] & 0x7F {
                126 => {
                    let mut b = [0; 2];
                    reader.read_exact(&mut b)?;
                    u16::from_be_bytes(b) as u64
                }
                127 => {
                    let mut b = [0; 8];
                    reader.read_exact(&mut b)?;
                    u64::from_be_bytes(b)
                }
                n => n as u64,
            };
            if length + message.len() as u64 > MAX_MESSAGE {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut mask = [0; 4];
            if head[1] & 0x80 != 0 {
                reader.read_exact(&mut mask)?;
            }
            let mut data = vec![0; length as usize];
            reader.read_exact(&mut data)?;
            data.iter_mut().zip(mask.iter().cycle()).for_each(|(d, m)| *d ^= m);
            match head[0] & 0x0F {
                8 => return Ok(None),
                9 => self.send(10, &data)?,
                0..=2 => {
                    message.extend_from_slice(&data);
                    if head[0] & 0x80 != 0 {
                        return Ok(Some(String::from_utf8_lossy(&message).into_owned()));
                    }
                }
                _ => {}
            }
        }
    }

    /// Also wakes a thread that is blocked sending to a page that stopped reading.
    fn close(&self) {
        self.open.store(false, Ordering::Release);
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

impl Sink for WebSocket {
    fn binary(&self, data: &[u8]) -> io::Result<()> {
        self.send(2, data)
    }

    fn text(&self, text: &str) -> io::Result<()> {
        self.send(1, text.as_bytes())
    }

    fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }
}

fn accept_key(key: &str) -> String {
    base64(&sha1(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes()))
}

/// The WebSocket handshake requires SHA-1; it protects nothing here.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h = [0x67452301u32, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut message = data.to_vec();
    message.push(0x80);
    message.resize(message.len().next_multiple_of(64) + if message.len() % 64 > 56 || message.len() % 64 == 0 { 64 } else { 0 }, 0);
    let end = message.len();
    message[end - 8..].copy_from_slice(&(data.len() as u64 * 8).to_be_bytes());
    for block in message.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (w, b) in w.iter_mut().zip(block.chunks_exact(4)) {
            *w = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, w) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*w);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
        }
        for (h, v) in h.iter_mut().zip([a, b, c, d, e]) {
            *h = h.wrapping_add(v);
        }
    }
    let mut out = [0; 20];
    out.chunks_exact_mut(4).zip(h).for_each(|(o, h)| o.copy_from_slice(&h.to_be_bytes()));
    out
}

fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let v = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= chunk.len() { ALPHABET[(v >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_from_the_rfc() {
        assert_eq!(accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        for n in 0..200 {
            sha1(&vec![b'a'; n]); // every padding length
        }
        let hex: String = sha1(&[b'a'; 55]).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "c1c8bbdc22796e28c0e15163d20899b65621d65a");
    }

    #[test]
    fn paths_are_decoded() {
        assert_eq!(percent_decode("/a%20b%2e%zz%4"), "/a b.%zz%4");
    }
}

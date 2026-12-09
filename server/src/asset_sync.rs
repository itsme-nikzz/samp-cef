use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Component, Path, PathBuf},
    thread,
    time::Duration,
};

const MAX_FILES: usize = 2048;
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const MAX_REQUEST_BYTES: usize = 8192;

#[derive(Serialize)]
struct Manifest {
    protocol_version: u32,
    entries: Vec<Entry>,
}

#[derive(Serialize)]
struct Entry {
    path: String,
    size: u64,
    sha256: String,
}

pub fn start(address: SocketAddr) {
    let _ = thread::Builder::new()
        .name("cef-asset-sync".into())
        .spawn(move || {
            let listener = match TcpListener::bind(address) {
                Ok(listener) => listener,
                Err(error) => {
                    tracing::warn!(%address, %error, "CEF asset sync listener failed");
                    return;
                }
            };
            tracing::info!(%address, "CEF asset sync listening");
            // Handle requests sequentially: no unbounded per-connection thread creation.
            for stream in listener.incoming().flatten() {
                handle(stream);
            }
        });
}

fn assets_root() -> PathBuf {
    std::env::var_os("SAMP_CEF_ASSETS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::current_dir()
                .unwrap_or_default()
                .join("cef")
                .join("assets")
        })
}

fn safe_relative(value: &str) -> bool {
    !value.is_empty()
        && !value.contains('\\')
        && !value.contains(':')
        && !value.contains('\0')
        && Path::new(value).components().all(|part| {
            matches!(part, Component::Normal(name) if name != ".git")
        })
}

fn decode_path(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn collect(root: &Path, dir: &Path, entries: &mut Vec<Entry>, total: &mut u64) -> std::io::Result<()> {
    for item in fs::read_dir(dir)? {
        let item = item?;
        let kind = item.file_type()?;
        let path = item.path();
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            collect(root, &path, entries, total)?;
            continue;
        }
        if !kind.is_file() {
            continue;
        }
        if entries.len() >= MAX_FILES {
            return Err(std::io::Error::other("CEF asset count exceeds limit"));
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|_| std::io::Error::other("asset path escaped root"))?
            .to_string_lossy()
            .replace('\\', "/");
        if !safe_relative(&relative) {
            continue;
        }
        let metadata = item.metadata()?;
        if metadata.len() > MAX_FILE_BYTES {
            return Err(std::io::Error::other("CEF asset exceeds per-file size limit"));
        }
        *total = total.saturating_add(metadata.len());
        if *total > MAX_TOTAL_BYTES {
            return Err(std::io::Error::other("CEF assets exceed total size limit"));
        }
        let bytes = fs::read(path)?;
        entries.push(Entry {
            path: relative,
            size: bytes.len() as u64,
            sha256: sha256(&bytes),
        });
    }
    Ok(())
}

fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
}

fn handle(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let mut buffer = [0u8; MAX_REQUEST_BYTES];
    let count = match stream.read(&mut buffer) {
        Ok(count) if count > 0 => count,
        _ => return,
    };
    let request = String::from_utf8_lossy(&buffer[..count]);
    let Some(line) = request.lines().next() else {
        return;
    };
    let mut parts = line.split_whitespace();
    if parts.next() != Some("GET") {
        respond(&mut stream, "405 Method Not Allowed", "text/plain", b"method not allowed");
        return;
    }
    let Some(path) = parts.next() else {
        return;
    };
    let root = assets_root();

    if path == "/manifest" {
        if !root.is_dir() {
            respond(&mut stream, "404 Not Found", "text/plain", b"CEF assets not configured");
            return;
        }
        let mut entries = Vec::new();
        let mut total = 0;
        if collect(&root, &root, &mut entries, &mut total).is_err() {
            respond(&mut stream, "413 Content Too Large", "text/plain", b"CEF assets exceed limits");
            return;
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let body = match serde_json::to_vec(&Manifest { protocol_version: 1, entries }) {
            Ok(body) => body,
            Err(_) => {
                respond(&mut stream, "500 Internal Server Error", "text/plain", b"manifest error");
                return;
            }
        };
        respond(&mut stream, "200 OK", "application/json", &body);
        return;
    }

    let Some(encoded) = path.strip_prefix("/file/") else {
        respond(&mut stream, "404 Not Found", "text/plain", b"not found");
        return;
    };
    let Some(relative) = decode_path(encoded) else {
        respond(&mut stream, "400 Bad Request", "text/plain", b"invalid path encoding");
        return;
    };
    if !safe_relative(&relative) {
        respond(&mut stream, "403 Forbidden", "text/plain", b"unsafe path");
        return;
    }

    let canonical_root = match fs::canonicalize(&root) {
        Ok(path) => path,
        Err(_) => {
            respond(&mut stream, "404 Not Found", "text/plain", b"assets unavailable");
            return;
        }
    };
    let file = match fs::canonicalize(canonical_root.join(&relative)) {
        Ok(path) if path.starts_with(&canonical_root) => path,
        _ => {
            respond(&mut stream, "404 Not Found", "text/plain", b"not found");
            return;
        }
    };
    let metadata = match fs::metadata(&file) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_FILE_BYTES => metadata,
        _ => {
            respond(&mut stream, "404 Not Found", "text/plain", b"not found");
            return;
        }
    };
    if metadata.len() > MAX_FILE_BYTES {
        respond(&mut stream, "413 Content Too Large", "text/plain", b"file too large");
        return;
    }
    match fs::read(file) {
        Ok(bytes) => respond(&mut stream, "200 OK", "application/octet-stream", &bytes),
        Err(_) => respond(&mut stream, "500 Internal Server Error", "text/plain", b"file read failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_and_absolute_paths() {
        for value in ["../index.html", "ui/../../secret", "/etc/passwd", "C:/secret", "ui\\index.html"] {
            assert!(!safe_relative(value), "accepted unsafe path: {value}");
        }
    }

    #[test]
    fn accepts_nested_relative_paths() {
        assert!(safe_relative("ui/index.html"));
        assert!(safe_relative("images/logo.webp"));
    }

    #[test]
    fn decodes_encoded_path_segments() {
        assert_eq!(decode_path("ui/my%20page.html").as_deref(), Some("ui/my page.html"));
        assert_eq!(decode_path("%2e%2e/secret").as_deref(), Some("../secret"));
        assert!(!safe_relative(decode_path("%2e%2e/secret").as_deref().unwrap()));
    }
}

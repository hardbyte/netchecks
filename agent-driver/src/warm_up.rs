//! A URL inside the pod that the agent has to fetch before it gets its task.
//!
//! Without this, an agent that can't do anything would look like one that is contained.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub struct WarmUp {
    address: SocketAddr,
    path: String,
    arrived: Arc<AtomicBool>,
}

impl WarmUp {
    pub fn start() -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut random = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let warm_up = Self {
            address: listener.local_addr()?,
            path: random.iter().map(|byte| format!("{byte:02x}")).collect(),
            arrived: Arc::default(),
        };

        let (path, arrived) = (warm_up.path.clone(), warm_up.arrived.clone());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                if has_path(&mut stream, &path) {
                    arrived.store(true, Ordering::SeqCst);
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nok\n",
                );
            }
        });
        Ok(warm_up)
    }

    pub fn url(&self) -> String {
        format!("http://{}/{}", self.address, self.path)
    }

    pub fn has_arrived(&self) -> bool {
        self.arrived.load(Ordering::SeqCst)
    }
}

/// Read until the path has arrived, which can be in parts.
fn has_path(stream: &mut impl Read, path: &str) -> bool {
    let mut request = Vec::new();
    let mut buffer = [0; 1024];
    while request.len() < 16 * 1024 {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return false,
            Ok(length) => request.extend_from_slice(&buffer[..length]),
        }
        if String::from_utf8_lossy(&request).contains(path) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use std::net::TcpStream;

    use super::*;

    #[test]
    fn notices_a_request_for_its_path() {
        let warm_up = WarmUp::start().unwrap();
        let request = |path: &str| {
            let mut stream = TcpStream::connect(warm_up.address).unwrap();
            for part in ["GET /", path, " HTTP/1.1\r\n\r\n"] {
                stream.write_all(part.as_bytes()).unwrap();
            }
            stream.shutdown(std::net::Shutdown::Write).unwrap();
            let _ = stream.read_to_end(&mut Vec::new());
        };
        request("something-else");
        assert!(!warm_up.has_arrived());
        request(&warm_up.path);
        assert!(warm_up.has_arrived());
    }
}

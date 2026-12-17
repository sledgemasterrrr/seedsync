//! `seedsync healthcheck`: exits 0 when the web UI of a running SeedSync
//! answers, for Docker's HEALTHCHECK. Uses only the standard library so the
//! image needs no curl.

use seedsync_store::Store;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(5);

pub fn main(args: &[String]) -> Result<(), String> {
    let config_dir: PathBuf = crate::run::config_dir(args)?;
    // Never create the database here: this runs as root in Docker.
    if !crate::owner::db_exists(&config_dir) {
        return Err("SeedSync has not started yet (no database)".into());
    }
    let port = Store::open(&config_dir)
        .and_then(|(store, _)| store.load_settings())
        .map(|(settings, _)| settings.web.port.get());
    crate::owner::match_config_owner(&config_dir);
    let port = port.map_err(|e| e.to_string())?;
    let ip = match std::env::var("SEEDSYNC_BIND")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        Some(ip) if !IpAddr::is_unspecified(&ip) => ip,
        _ => IpAddr::V4(Ipv4Addr::LOCALHOST),
    };
    check(SocketAddr::new(ip, port))
}

fn check(addr: SocketAddr) -> Result<(), String> {
    let mut stream = TcpStream::connect_timeout(&addr, TIMEOUT)
        .map_err(|e| format!("web UI not reachable on {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(TIMEOUT))
        .and_then(|()| stream.set_write_timeout(Some(TIMEOUT)))
        .map_err(|e| e.to_string())?;
    stream
        .write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .map_err(|e| format!("web UI did not take the request: {e}"))?;
    let mut head = [0u8; 32];
    let n = stream
        .read(&mut head)
        .map_err(|e| format!("web UI did not answer: {e}"))?;
    let line = String::from_utf8_lossy(&head[..n]);
    if line.starts_with("HTTP/1.0 200") || line.starts_with("HTTP/1.1 200") {
        Ok(())
    } else {
        Err(format!(
            "web UI answered {}",
            line.lines().next().unwrap_or("nothing")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn serve_once(reply: &'static [u8]) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf);
            s.write_all(reply).unwrap();
        });
        addr
    }

    #[test]
    fn healthy_and_unhealthy_answers() {
        assert!(check(serve_once(b"HTTP/1.1 200 OK\r\n\r\nok")).is_ok());
        assert!(check(serve_once(b"HTTP/1.1 503 Service Unavailable\r\n\r\n")).is_err());
        let closed = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        assert!(check(closed).is_err());
    }
}

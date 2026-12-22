//! A loopback HTTP server that answers every request 200 with the fuzz input,
//! so the real clients parse it as a backend's response.

use std::future::Future;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{LazyLock, Mutex};

static BODY: Mutex<Vec<u8>> = Mutex::new(Vec::new());

pub static URL: LazyLock<String> = LazyLock::new(|| {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let (mut req, mut buf) = (Vec::new(), [0; 4096]);
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let body = BODY.lock().unwrap().clone();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s
                .write_all(head.as_bytes())
                .and_then(|_| s.write_all(&body));
        }
    });
    url
});

static RT: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
});

pub fn answer<F: Future>(body: &[u8], f: F) -> F::Output {
    *BODY.lock().unwrap() = body.to_vec();
    RT.block_on(f)
}

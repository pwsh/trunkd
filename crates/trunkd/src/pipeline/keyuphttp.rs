// SPDX-License-Identifier: GPL-3.0-or-later
//! The HTTP client for everything the recorder sends Keyup besides calls:
//! observations, radio events, event-log archives, status and desired state.
//!
//! None of it follows a redirect. A login proxy in front of Keyup answers
//! `302 /login`; followed, the POST becomes a GET of a page that answers 200,
//! and what was sent counts as delivered.

use std::time::Duration;

use ureq::http::Response;
use ureq::{Agent, Body, Error};

/// An agent whose requests take at most `timeout`, connect through reply.
pub(crate) fn agent(timeout: Duration) -> Agent {
    trunkd_uplink::http::agent_config()
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .build()
        .into()
}

/// The result of a request made with [`agent`], with a redirect reported as
/// the failure it is, like any other status that is not a success.
pub(crate) fn answer(result: Result<Response<Body>, Error>) -> Result<Response<Body>, Error> {
    let resp = result?;
    // Not an error to `ureq`, which only counts 4xx and 5xx.
    if resp.status().is_redirection() {
        return Err(Error::StatusCode(resp.status().as_u16()));
    }
    Ok(resp)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// A login proxy: `/login` answers 200 with a page, everything else is
    /// redirected there. Returns its base URL and the request lines it saw.
    pub(crate) fn login_proxy() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for mut sock in listener.incoming().flatten() {
                let mut raw = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    let n = sock.read(&mut buf).unwrap_or(0);
                    raw.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&raw);
                    let done = text.split_once("\r\n\r\n").is_some_and(|(head, _)| {
                        let len = head
                            .to_ascii_lowercase()
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                            .unwrap_or(0usize);
                        raw.len() >= head.len() + 4 + len
                    });
                    if n == 0 || done {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&raw);
                let line = text.lines().next().unwrap_or_default().to_owned();
                let reply: &[u8] = if line.contains(" /login ") {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\n<html>"
                } else {
                    b"HTTP/1.1 302 Found\r\nLocation: /login\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                log.lock().expect("lock").push(line);
                let _ = sock.write_all(reply);
            }
        });
        (url, seen)
    }

    #[test]
    fn a_redirect_is_a_failure_and_is_not_followed() {
        let (url, seen) = login_proxy();
        let agent = agent(Duration::from_secs(5));
        let post = answer(agent.post(format!("{url}/api/x")).send("{}"));
        assert!(matches!(post, Err(Error::StatusCode(302))), "{post:?}");
        let get = answer(agent.get(format!("{url}/api/x")).call());
        assert!(matches!(get, Err(Error::StatusCode(302))), "{get:?}");
        let seen = seen.lock().expect("lock");
        assert!(seen.iter().all(|l| l.contains(" /api/x ")), "{seen:?}");
    }
}

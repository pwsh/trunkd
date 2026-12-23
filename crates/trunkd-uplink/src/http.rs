// SPDX-License-Identifier: GPL-3.0-or-later
//! Where every HTTP client in the recorder starts.

use ureq::config::ConfigBuilder;
use ureq::typestate::AgentScope;

/// A new agent's configuration, with TLS ready to use.
///
/// Use this and not `ureq::Agent::config_builder`: ureq is built without a
/// cryptography library of its own, and an agent made without one panics on
/// its first `https://` request.
pub fn agent_config() -> ConfigBuilder<AgentScope> {
    // Deprecated for having no post-quantum key exchange, which these uploads
    // do without; the alternative is described in the workspace `Cargo.toml`.
    #[allow(deprecated)]
    let ring = rustls::crypto::ring::default_provider();
    // An error only says that a provider is already installed.
    let _ = ring.install_default();
    ureq::Agent::config_builder()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// The request has to get as far as the TLS handshake and fail there, on a
    /// server that does not speak TLS.
    #[test]
    fn an_https_request_has_a_crypto_provider() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            let mut hello = [0u8; 3];
            s.read_exact(&mut hello).expect("a TLS record");
            let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            hello
        });
        let agent: ureq::Agent = agent_config().build().into();
        let result = agent.get(format!("https://{addr}/")).call();
        assert!(result.is_err());
        // A TLS handshake record, version 3.x.
        assert_eq!(server.join().expect("server")[..2], [0x16, 0x03]);
    }
}

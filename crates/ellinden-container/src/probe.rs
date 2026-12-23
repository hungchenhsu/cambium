//! Checks that a listener of the deployment answers.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};

use crate::Result;

const TIMEOUT: Duration = Duration::from_secs(2);

/// Whether something accepts TCP connections at `address`.
pub fn accepts_connections(address: &str) -> Result<bool> {
    let address: SocketAddr = address
        .parse()
        .map_err(|_| format!("{address} is not an IP address and port"))?;
    Ok(TcpStream::connect_timeout(&address, TIMEOUT).is_ok())
}

/// Whether the MCP endpoint at `address` refuses a request without a token,
/// which shows that it serves requests and checks them.
pub fn requires_a_token(address: &str) -> bool {
    status(address, "/mcp").is_ok_and(|status| status == "401")
}

fn status(address: &str, path: &str) -> Result<String> {
    let mut stream = TcpStream::connect_timeout(&address.parse()?, TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes())?;
    // "HTTP/1.1 401" is all that is needed.
    let mut start = [0; 12];
    stream.read_exact(&mut start)?;
    let start = std::str::from_utf8(&start)?;
    Ok(start
        .strip_prefix("HTTP/1.1 ")
        .ok_or("not an HTTP/1.1 response")?
        .to_owned())
}

#[cfg(test)]
mod tests {
    use std::{net::TcpListener, thread};

    use super::*;

    /// Whether a server that sends `response` counts as healthy.
    fn healthy(response: &str) -> bool {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                stream.write_all(response.as_bytes()).unwrap();
                request
            });
            let healthy = requires_a_token(&address);
            let request = server.join().unwrap();
            assert!(request.starts_with(b"GET /mcp HTTP/1.1\r\n"));
            healthy
        })
    }

    #[test]
    fn only_a_401_response_is_healthy() {
        assert!(healthy("HTTP/1.1 401 Unauthorized\r\n\r\n"));
        assert!(!healthy("HTTP/1.1 200 OK\r\n\r\n"));
        assert!(!healthy("HTTP/1.1 503 \r\n\r\n"));
        assert!(!healthy("HTTP"));
    }

    #[test]
    fn a_closed_port_is_a_no_and_a_bad_address_is_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        assert!(accepts_connections(&address).unwrap());
        drop(listener);
        assert!(!accepts_connections(&address).unwrap());
        assert!(!requires_a_token(&address));
        assert!(accepts_connections("enroute:8082").is_err());
    }
}

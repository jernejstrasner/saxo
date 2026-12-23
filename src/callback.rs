use anyhow::{Context, Result, bail, ensure};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};
use url::Url;

pub struct Callback {
    listener: TcpListener,
    path: String,
    pub redirect: String,
}

impl Callback {
    pub fn bind(redirect: &str, pkce: bool) -> Result<Self> {
        let mut url = local_url(redirect)?;
        let port = match url.port() {
            Some(port) if port != 0 => port,
            None if pkce => 0,
            _ => {
                bail!("Register a localhost URL with an explicit port, e.g. http://localhost:8080/")
            }
        };
        let listener = TcpListener::bind(("127.0.0.1", port)).with_context(|| {
            format!("Cannot listen on 127.0.0.1:{port}. Check for another service on this port")
        })?;
        listener.set_nonblocking(true)?;
        // Saxo allows an ephemeral port for PKCE. Otherwise preserve the exact registered spelling.
        let redirect = if port == 0 {
            url.set_port(Some(listener.local_addr()?.port()))
                .map_err(|_| anyhow::anyhow!("Invalid port"))?;
            url.to_string()
        } else {
            redirect.to_owned()
        };
        Ok(Self {
            listener,
            path: url.path().to_owned(),
            redirect,
        })
    }

    pub fn wait(self, state: &str) -> Result<String> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(300) {
            let (mut stream, _) = match self.listener.accept() {
                Ok(pair) => pair,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(75));
                    continue;
                }
                Err(err) => return Err(err.into()),
            };
            stream.set_nonblocking(false)?;
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            stream.set_write_timeout(Some(Duration::from_secs(2)))?;
            let result = read_request(&stream)
                .ok()
                .and_then(|line| parse(&line, &self.path, state));
            let (status, body) = match &result {
                Some(Ok(_)) => (
                    "200 OK",
                    "Saxo sign-in received. Return to your terminal to confirm completion.",
                ),
                Some(Err(_)) => (
                    "400 Bad Request",
                    "Saxo sign-in declined. Return to your terminal.",
                ),
                None => (
                    "400 Bad Request",
                    "Invalid callback. Check the redirect URL and restart login if necessary.",
                ),
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            if let Some(result) = result {
                return result;
            }
        }
        bail!("Sign-in timed out. Check the registered redirect URL and try again")
    }
}

fn local_url(redirect: &str) -> Result<Url> {
    let url = Url::parse(redirect).context("Invalid redirect URL")?;
    ensure!(
        url.scheme() == "http"
            && matches!(url.host_str(), Some("localhost" | "127.0.0.1"))
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Use an HTTP localhost or 127.0.0.1 redirect without credentials, query, or fragment"
    );
    Ok(url)
}

fn read_request(stream: &TcpStream) -> Result<String> {
    let mut lines = BufReader::new(stream.take(16384)).lines();
    let line = lines.next().context("Empty request")??;
    for header in lines {
        if header?.is_empty() {
            return Ok(line);
        }
    }
    bail!("Incomplete request")
}

fn parse(line: &str, path: &str, expected: &str) -> Option<Result<String>> {
    let target = line.strip_prefix("GET ")?.split_ascii_whitespace().next()?;
    let (actual, query) = target.split_once('?')?;
    if actual != path {
        return None;
    }
    let mut state = None;
    let mut code = None;
    let mut denied = false;
    for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match name.as_ref() {
            "state" if state.is_none() => state = Some(value),
            "code" if code.is_none() => code = Some(value),
            "state" | "code" => return None,
            "error" => denied = true,
            _ => {}
        }
    }
    if state.as_deref() != Some(expected) {
        return None;
    }
    if denied {
        return Some(Err(anyhow::anyhow!("Saxo declined authorization")));
    }
    Some(Ok(code.filter(|s| !s.is_empty())?.into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_external_redirects() {
        for url in [
            "https://example.com",
            "http://localhost.evil.net:8080",
            "http://localhost:8080/#x",
            "http://x@localhost:8080",
        ] {
            assert!(local_url(url).is_err());
        }
    }
    #[test]
    fn callback_requires_exact_path_and_unique_state_and_code() {
        for line in [
            "GET /x?state=s&code=c",
            "GET /?code=c",
            "GET /?state=s&state=f&code=c",
            "GET /?state=f&code=c",
            "GET /?state=s&code=c&code=d",
            "GET /?state=s&code=",
        ] {
            assert!(parse(line, "/", "s").is_none());
        }
        assert!(
            parse("GET /?state=s&error=denied", "/", "s")
                .unwrap()
                .is_err()
        );
        assert_eq!(
            parse("GET /?code=a%2Bb&state=s HTTP/1.1", "/", "s")
                .unwrap()
                .unwrap(),
            "a+b"
        );
    }
    #[test]
    fn browser_round_trip() {
        let callback = Callback::bind("http://localhost/cb", true).unwrap();
        let addr = callback.listener.local_addr().unwrap();
        let browser = thread::spawn(move || {
            let mut socket = TcpStream::connect(addr).unwrap();
            write!(
                socket,
                "GET /cb?state=xyz&code=sample HTTP/1.1\r\nHost: localhost\r\n\r\n"
            )
            .unwrap();
            let mut reply = String::new();
            socket.read_to_string(&mut reply).unwrap();
            assert!(reply.starts_with("HTTP/1.1 200"));
            assert!(!reply.contains("sample"));
        });
        assert_eq!(callback.wait("xyz").unwrap(), "sample");
        browser.join().unwrap();
    }
}

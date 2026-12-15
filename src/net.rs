use std::cell::RefCell;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;

use dekopon_provider_sdk::provider::{Header, HttpError, HttpErrorCode, Request, Response};

use crate::remote::Transport;

/// `dekopon:http/client`'s `send` over plain HTTP/1.1, for native tests against a loopback
/// `git http-backend`. It records every request it sends.
#[derive(Default)]
pub struct Loopback {
    sent: RefCell<Vec<(String, String)>>,
}

impl Loopback {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Each request's method and URI, in order.
    #[must_use]
    pub fn sent(&self) -> Vec<(String, String)> {
        self.sent.borrow().clone()
    }
}

fn failed(code: HttpErrorCode, message: impl Into<String>) -> HttpError {
    HttpError {
        code,
        message: message.into(),
    }
}

impl Transport for Loopback {
    fn send(&self, request: Request) -> Result<Response, HttpError> {
        self.sent
            .borrow_mut()
            .push((request.method.clone(), request.uri.clone()));
        let rest = request
            .uri
            .strip_prefix("http://")
            .ok_or_else(|| failed(HttpErrorCode::InvalidUri, "only http:// on loopback"))?;
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let mut stream = TcpStream::connect(authority)
            .map_err(|error| failed(HttpErrorCode::Connect, error.to_string()))?;
        let mut head = format!(
            "{} {} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nContent-Length: {}\r\n",
            request.method,
            if path.is_empty() { "/" } else { path },
            request.body.len()
        );
        for Header { name, value } in &request.headers {
            head.push_str(&format!("{name}: {}\r\n", String::from_utf8_lossy(value)));
        }
        head.push_str("\r\n");
        stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.write_all(&request.body))
            .map_err(|error| failed(HttpErrorCode::Connect, error.to_string()))?;
        let mut reader = BufReader::new(stream);
        let protocol = |error: std::io::Error| failed(HttpErrorCode::Protocol, error.to_string());
        let mut line = String::new();
        reader.read_line(&mut line).map_err(protocol)?;
        let status = line
            .split(' ')
            .nth(1)
            .and_then(|code| code.parse().ok())
            .ok_or_else(|| failed(HttpErrorCode::Protocol, "no status line"))?;
        let mut headers = Vec::new();
        let mut length = None;
        let mut chunked = false;
        loop {
            line.clear();
            reader.read_line(&mut line).map_err(protocol)?;
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':') {
                let value = value.trim();
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.parse::<usize>().ok();
                }
                if name.eq_ignore_ascii_case("transfer-encoding")
                    && value.eq_ignore_ascii_case("chunked")
                {
                    chunked = true;
                }
                headers.push(Header {
                    name: name.to_owned(),
                    value: value.as_bytes().to_vec(),
                });
            }
        }
        let mut body = Vec::new();
        if chunked {
            loop {
                line.clear();
                reader.read_line(&mut line).map_err(protocol)?;
                let size = usize::from_str_radix(line.trim(), 16)
                    .map_err(|_| failed(HttpErrorCode::Protocol, "bad chunk size"))?;
                if size == 0 {
                    break;
                }
                let mut chunk = vec![0; size + 2];
                reader.read_exact(&mut chunk).map_err(protocol)?;
                body.extend_from_slice(&chunk[..size]);
            }
        } else if let Some(length) = length {
            body.resize(length, 0);
            reader.read_exact(&mut body).map_err(protocol)?;
        } else {
            reader.read_to_end(&mut body).map_err(protocol)?;
        }
        Ok(Response {
            status,
            headers,
            body,
        })
    }
}

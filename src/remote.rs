use std::cell::Cell;

use dekopon_provider_sdk::provider::{Header, Http, HttpError, Request, Response, method};
use gix_hash::ObjectId;

use crate::error::GitError;
use crate::pkt::{self, DELIM, FLUSH, Pkt, Reader};

const AGENT: &str = concat!("agent=dekopon-git-provider/", env!("CARGO_PKG_VERSION"));

/// `dekopon:http/client`'s `send`: the component's import, or a native adapter in tests.
pub trait Transport {
    fn send(&self, request: Request) -> Result<Response, HttpError>;
}

impl Transport for Http {
    fn send(&self, request: Request) -> Result<Response, HttpError> {
        Self::send(self, request)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteRef {
    pub id: ObjectId,
    pub name: String,
    pub symref_target: Option<String>,
}

impl RemoteRef {
    pub(crate) fn branch(&self) -> Option<&str> {
        self.symref_target
            .as_deref()
            .filter(|target| crate::odb::refname_ok(target))
            .and_then(|target| target.strip_prefix("refs/heads/"))
            .filter(|branch| *branch != "HEAD")
    }
}

#[derive(Default)]
pub(crate) struct Want {
    pub(crate) wants: Vec<ObjectId>,
    pub(crate) haves: Vec<ObjectId>,
    pub(crate) shallow: Vec<ObjectId>,
    pub(crate) depth: Depth,
    pub(crate) blob_limit: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Depth {
    /// `--depth N`: history N commits deep from each want.
    Shallow(u32),
    /// `--deepen N`: N commits deeper than the repository's shallow boundary.
    Deepen(u32),
}

impl Default for Depth {
    fn default() -> Self {
        Self::Shallow(1)
    }
}

pub(crate) struct Fetched {
    pub(crate) shallow: Vec<ObjectId>,
    pub(crate) unshallow: Vec<ObjectId>,
    pub(crate) pack: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Traffic {
    pub requests: u32,
    pub received: u64,
}

/// A protocol-v2 smart-HTTP client for one repository URL. The URL is built from the owner's
/// base URL and a checked `OWNER/REPO`; nothing the agent types names the origin.
pub(crate) struct Remote<'a, T: Transport> {
    transport: &'a T,
    url: String,
    traffic: Cell<Traffic>,
}

impl<'a, T: Transport> Remote<'a, T> {
    pub(crate) const fn new(transport: &'a T, url: String) -> Self {
        Self {
            transport,
            url,
            traffic: Cell::new(Traffic {
                requests: 0,
                received: 0,
            }),
        }
    }

    pub(crate) fn traffic(&self) -> Traffic {
        self.traffic.get()
    }

    fn call(&self, request: Request) -> Result<Vec<u8>, GitError> {
        let mut traffic = self.traffic.get();
        traffic.requests += 1;
        self.traffic.set(traffic);
        let response = self.transport.send(request).map_err(|error| {
            GitError::fatal(format!(
                "unable to access '{}/': {}: {}",
                self.url, error.code, error.message
            ))
        })?;
        let mut traffic = self.traffic.get();
        traffic.received += response.body.len() as u64;
        self.traffic.set(traffic);
        if response.status == 200 {
            return Ok(response.body);
        }
        Err(self.refusal(&response))
    }

    fn refusal(&self, response: &Response) -> GitError {
        let status = response.status;
        let mut message = match status {
            404 => format!(
                "repository '{}/' not found, or this command's credential can't see it",
                self.url
            ),
            401 => format!("Authentication failed for '{}/'", self.url),
            _ => format!(
                "unable to access '{}/': The requested URL returned error: {status}",
                self.url
            ),
        };
        let header = |name: &str| {
            response
                .headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case(name))
                .map(|h| h.value.trim_ascii())
        };
        if !matches!(status, 401 | 404)
            && header("content-type").is_some_and(|value| {
                value
                    .split(|&b| b == b';')
                    .next()
                    .is_some_and(|mime| mime.trim_ascii().eq_ignore_ascii_case(b"text/plain"))
            })
        {
            let end = response
                .body
                .iter()
                .position(|b| matches!(b, b'\r' | b'\n'))
                .unwrap_or(response.body.len());
            let line = String::from_utf8_lossy(&response.body[..end]);
            let mut chars = line
                .chars()
                .take_while(|c| !matches!(c, '\u{85}' | '\u{2028}' | '\u{2029}'))
                .filter(|c| !c.is_control());
            let mut reason: String = chars.by_ref().take(200).collect();
            if chars.next().is_some() {
                reason.push('…');
            }
            if !reason.is_empty() {
                message.push('\n');
                message.push_str(&reason);
            }
        }
        let retry = header("retry-after");
        if let Some(value) = retry
            && let Ok(wait) = std::str::from_utf8(value)
        {
            if let Ok(seconds) = wait.parse::<u64>() {
                let unit = if seconds == 1 { "second" } else { "seconds" };
                message.push_str(&format!("\nTry again after {seconds} {unit}."));
            } else if let Ok(date) = wait.parse::<httpdate::HttpDate>() {
                message.push_str(&format!("\nTry again after {date}."));
            }
        }
        if status == 429 || retry.is_some() {
            GitError::temporary(message)
        } else {
            GitError::fatal(message)
        }
    }

    fn header(name: &str, value: &str) -> Result<Header, GitError> {
        Header::text(name, value)
            .map_err(|error| GitError::fatal(format!("header {name}: {error}")))
    }

    /// The discovery GET: the server must speak protocol v2 with shallow fetches.
    pub(crate) fn discover(&self, filtered: bool) -> Result<(), GitError> {
        let request = Request::new(
            method::GET,
            format!("{}/info/refs?service=git-upload-pack", self.url),
        )
        .map_err(|error| GitError::fatal(error.to_string()))?
        .with_header(Self::header("Git-Protocol", "version=2")?);
        let body = self.call(request)?;
        let mut reader = Reader::new(&body);
        let mut first = reader.expect()?;
        if first
            .text()
            .is_some_and(|text| text.starts_with("# service="))
        {
            while reader.expect()? != Pkt::Flush {}
            first = reader.expect()?;
        }
        if first.text() != Some("version 2") {
            return Err(GitError::fatal(format!(
                "'{}/' does not speak git protocol version 2",
                self.url
            )));
        }
        let mut shallow = false;
        let mut filter = false;
        while let Some(pkt) = reader.next()? {
            match pkt.text() {
                Some(text) if text.starts_with("fetch") => {
                    if let Some(features) = text.strip_prefix("fetch=") {
                        shallow = features.split(' ').any(|f| f == "shallow");
                        filter = features.split(' ').any(|f| f == "filter");
                    }
                }
                Some(text)
                    if text.starts_with("object-format=") && text != "object-format=sha1" =>
                {
                    return Err(GitError::fatal(format!(
                        "'{}/' uses {text}; this provider fetches sha1 repositories",
                        self.url
                    )));
                }
                _ => {}
            }
        }
        if !shallow {
            return Err(GitError::fatal(format!(
                "'{}/' does not offer shallow fetches",
                self.url
            )));
        }
        if filtered && !filter {
            return Err(GitError::fatal(
                "origin does not offer filters. Clone without --filter",
            ));
        }
        Ok(())
    }

    fn post(&self, body: Vec<u8>) -> Result<Vec<u8>, GitError> {
        let request = Request::new(method::POST, format!("{}/git-upload-pack", self.url))
            .map_err(|error| GitError::fatal(error.to_string()))?
            .with_header(Self::header("Git-Protocol", "version=2")?)
            .with_header(Self::header(
                "Content-Type",
                "application/x-git-upload-pack-request",
            )?)
            .with_header(Self::header(
                "Accept",
                "application/x-git-upload-pack-result",
            )?)
            .with_body(body);
        self.call(request)
    }

    fn command(name: &str) -> Vec<u8> {
        let mut body = Vec::new();
        pkt::line(&mut body, &format!("command={name}"));
        pkt::line(&mut body, AGENT);
        pkt::line(&mut body, "object-format=sha1");
        body.extend_from_slice(DELIM);
        body
    }

    pub(crate) fn ls_refs(&self, prefixes: &[String]) -> Result<Vec<RemoteRef>, GitError> {
        let mut body = Self::command("ls-refs");
        pkt::line(&mut body, "symrefs");
        for prefix in prefixes {
            pkt::line(&mut body, &format!("ref-prefix {prefix}"));
        }
        body.extend_from_slice(FLUSH);
        let response = self.post(body)?;
        let mut reader = Reader::new(&response);
        let mut refs = Vec::new();
        loop {
            match reader.expect()? {
                Pkt::Flush => return Ok(refs),
                pkt => {
                    let text = pkt
                        .text()
                        .ok_or_else(|| pkt::protocol("an ls-refs line is not text"))?;
                    if let Some(message) = text.strip_prefix("ERR ") {
                        return Err(GitError::fatal(format!("remote error: {message}")));
                    }
                    let mut parts = text.split(' ');
                    let id = parts
                        .next()
                        .and_then(|hex| ObjectId::from_hex(hex.as_bytes()).ok())
                        .ok_or_else(|| pkt::protocol("an ls-refs line has no object id"))?;
                    let name = parts
                        .next()
                        .ok_or_else(|| pkt::protocol("an ls-refs line has no name"))?
                        .to_owned();
                    let symref_target = parts
                        .find_map(|attr| attr.strip_prefix("symref-target:"))
                        .map(str::to_owned);
                    refs.push(RemoteRef {
                        id,
                        name,
                        symref_target,
                    });
                }
            }
        }
    }

    pub(crate) fn fetch(&self, want: &Want) -> Result<Fetched, GitError> {
        let mut body = Self::command("fetch");
        if let Some(bytes) = want.blob_limit {
            pkt::line(&mut body, &format!("filter blob:limit={bytes}"));
        } else {
            pkt::line(&mut body, "thin-pack");
        }
        pkt::line(&mut body, "ofs-delta");
        pkt::line(&mut body, "no-progress");
        for id in &want.shallow {
            pkt::line(&mut body, &format!("shallow {id}"));
        }
        match want.depth {
            Depth::Shallow(depth) => pkt::line(&mut body, &format!("deepen {depth}")),
            Depth::Deepen(depth) => {
                pkt::line(&mut body, &format!("deepen {depth}"));
                pkt::line(&mut body, "deepen-relative");
            }
        }
        for id in &want.wants {
            pkt::line(&mut body, &format!("want {id}"));
        }
        for id in &want.haves {
            pkt::line(&mut body, &format!("have {id}"));
        }
        pkt::line(&mut body, "done");
        body.extend_from_slice(FLUSH);
        let response = self.post(body)?;
        parse_fetch(&response)
    }
}

fn parse_fetch(response: &[u8]) -> Result<Fetched, GitError> {
    let mut reader = Reader::new(response);
    let mut fetched = Fetched {
        shallow: Vec::new(),
        unshallow: Vec::new(),
        pack: Vec::new(),
    };
    loop {
        let pkt = reader.expect()?;
        let section = pkt
            .text()
            .ok_or_else(|| pkt::protocol("a fetch response section has no header"))?;
        if let Some(message) = section.strip_prefix("ERR ") {
            return Err(GitError::fatal(format!("remote error: {message}")));
        }
        match section {
            "packfile" => break,
            "acknowledgments" | "shallow-info" | "wanted-refs" | "packfile-uris" => {}
            other => {
                return Err(pkt::protocol(&format!(
                    "unexpected fetch response section '{other}'"
                )));
            }
        }
        loop {
            match reader.expect()? {
                Pkt::Delim => break,
                Pkt::Flush | Pkt::End => {
                    return Err(pkt::protocol(
                        "the fetch response ended before its packfile",
                    ));
                }
                line => {
                    let text = line.text().unwrap_or_default();
                    let id = |hex: &str| {
                        ObjectId::from_hex(hex.as_bytes())
                            .map_err(|_| pkt::protocol("a shallow line has no object id"))
                    };
                    if section == "shallow-info" {
                        if let Some(hex) = text.strip_prefix("shallow ") {
                            fetched.shallow.push(id(hex)?);
                        } else if let Some(hex) = text.strip_prefix("unshallow ") {
                            fetched.unshallow.push(id(hex)?);
                        } else {
                            return Err(pkt::protocol("an unknown shallow-info line"));
                        }
                    }
                }
            }
        }
    }
    loop {
        match reader.expect()? {
            Pkt::Flush | Pkt::End => break,
            Pkt::Delim => return Err(pkt::protocol("a delimiter inside the packfile")),
            Pkt::Data(bytes) => match bytes.split_first() {
                Some((1, rest)) => fetched.pack.extend_from_slice(rest),
                Some((2, _)) => {}
                Some((3, message)) => {
                    return Err(GitError::fatal(format!(
                        "remote error: {}",
                        String::from_utf8_lossy(message).trim_end()
                    )));
                }
                _ => return Err(pkt::protocol("a packfile line on an unknown band")),
            },
        }
    }
    Ok(fetched)
}

#[cfg(test)]
mod tests {
    use super::parse_fetch;
    use crate::pkt;

    #[test]
    fn a_fetch_response_yields_shallow_lines_and_the_demultiplexed_pack() {
        let mut body = Vec::new();
        pkt::line(&mut body, "shallow-info");
        pkt::line(&mut body, &format!("shallow {}", "a".repeat(40)));
        pkt::line(&mut body, &format!("unshallow {}", "b".repeat(40)));
        body.extend_from_slice(b"0001");
        pkt::line(&mut body, "packfile");
        pkt::data(&mut body, b"\x02progress");
        pkt::data(&mut body, b"\x01PA");
        pkt::data(&mut body, b"\x01CK");
        body.extend_from_slice(b"0000");
        let fetched = parse_fetch(&body).unwrap();
        assert_eq!(fetched.pack, b"PACK");
        assert_eq!(fetched.shallow.len(), 1);
        assert_eq!(fetched.unshallow.len(), 1);
        let mut error = Vec::new();
        pkt::line(&mut error, "packfile");
        pkt::data(&mut error, b"\x03upload-pack: not our ref");
        let error = parse_fetch(&error).err().unwrap().to_string();
        assert_eq!(error, "fatal: remote error: upload-pack: not our ref");
        let mut traversal = Vec::new();
        pkt::line(&mut traversal, "shallow-info");
        pkt::line(&mut traversal, "shallow ../../etc");
        assert!(parse_fetch(&traversal).is_err());
    }
}

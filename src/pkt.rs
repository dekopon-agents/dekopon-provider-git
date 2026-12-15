use crate::error::GitError;

pub(crate) const FLUSH: &[u8] = b"0000";
pub(crate) const DELIM: &[u8] = b"0001";
const MAX_PKT: usize = 65_520;

pub(crate) fn line(out: &mut Vec<u8>, text: &str) {
    data(out, format!("{text}\n").as_bytes());
}

pub(crate) fn data(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(format!("{:04x}", bytes.len() + 4).as_bytes());
    out.extend_from_slice(bytes);
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Pkt<'a> {
    Data(&'a [u8]),
    Flush,
    Delim,
    End,
}

impl<'a> Pkt<'a> {
    /// A data line without its trailing newline, as text.
    pub(crate) fn text(&self) -> Option<&'a str> {
        match self {
            Self::Data(bytes) => {
                std::str::from_utf8(bytes.strip_suffix(b"\n").unwrap_or(bytes)).ok()
            }
            _ => None,
        }
    }
}

pub(crate) struct Reader<'a> {
    buf: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub(crate) const fn new(buf: &'a [u8]) -> Self {
        Self { buf, at: 0 }
    }

    pub(crate) fn next(&mut self) -> Result<Option<Pkt<'a>>, GitError> {
        if self.at == self.buf.len() {
            return Ok(None);
        }
        let head = self
            .buf
            .get(self.at..self.at + 4)
            .ok_or_else(|| protocol("the response ends inside a pkt-line length"))?;
        let len = std::str::from_utf8(head)
            .ok()
            .and_then(|hex| usize::from_str_radix(hex, 16).ok())
            .ok_or_else(|| protocol("a pkt-line length is not hexadecimal"))?;
        let pkt = match len {
            0 => Pkt::Flush,
            1 => Pkt::Delim,
            2 => Pkt::End,
            3 => return Err(protocol("a pkt-line length of 3")),
            len if len > MAX_PKT + 4 => return Err(protocol("a pkt-line over 65520 bytes")),
            len => Pkt::Data(
                self.buf
                    .get(self.at + 4..self.at + len)
                    .ok_or_else(|| protocol("the response ends inside a pkt-line"))?,
            ),
        };
        self.at += len.max(4);
        Ok(Some(pkt))
    }

    /// The next packet, which must exist.
    pub(crate) fn expect(&mut self) -> Result<Pkt<'a>, GitError> {
        self.next()?
            .ok_or_else(|| protocol("the response ended early"))
    }
}

pub(crate) fn protocol(what: &str) -> GitError {
    GitError::fatal(format!("protocol error: {what}"))
}

#[cfg(test)]
mod tests {
    use super::{Pkt, Reader, data, line};

    #[test]
    fn round_trips_data_and_special_packets() {
        let mut out = Vec::new();
        line(&mut out, "command=fetch");
        out.extend_from_slice(b"00010000");
        data(&mut out, b"\x01PACK");
        out.extend_from_slice(b"0002");
        assert_eq!(&out[..4], b"0012");
        let mut reader = Reader::new(&out);
        assert_eq!(
            reader.next().unwrap().unwrap().text(),
            Some("command=fetch")
        );
        assert_eq!(reader.next().unwrap(), Some(Pkt::Delim));
        assert_eq!(reader.next().unwrap(), Some(Pkt::Flush));
        assert_eq!(reader.next().unwrap(), Some(Pkt::Data(b"\x01PACK")));
        assert_eq!(reader.next().unwrap(), Some(Pkt::End));
        assert_eq!(reader.next().unwrap(), None);
        assert!(Reader::new(b"00").next().is_err());
        assert!(Reader::new(b"0003").next().is_err());
        assert!(Reader::new(b"0010abc").next().is_err());
    }
}

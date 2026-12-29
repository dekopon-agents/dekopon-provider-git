use crate::error::GitError;

pub(crate) const fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

pub(crate) struct Fields<'a> {
    pub(crate) author: &'a [u8],
    pub(crate) committer: &'a [u8],
    pub(crate) message: &'a [u8],
}

pub(crate) fn fields(raw: &[u8]) -> Fields<'_> {
    let (header, message) = raw
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .map_or((raw, &[][..]), |at| (&raw[..=at], &raw[at + 2..]));
    let mut author: &[u8] = &[];
    let mut committer: &[u8] = &[];
    for line in header.split(|&byte| byte == b'\n') {
        if author.is_empty()
            && let Some(rest) = line.strip_prefix(b"author ")
        {
            author = rest;
        } else if committer.is_empty()
            && let Some(rest) = line.strip_prefix(b"committer ")
        {
            committer = rest;
        }
    }
    Fields {
        author,
        committer,
        message,
    }
}

pub(crate) struct Ident<'a> {
    pub(crate) name: &'a [u8],
    pub(crate) email: &'a [u8],
    pub(crate) date: Option<(&'a [u8], i64, i32)>,
}

pub(crate) fn ident(line: &[u8]) -> Ident<'_> {
    let Some(open) = line.iter().position(|&byte| byte == b'<') else {
        return Ident {
            name: line,
            email: &[],
            date: None,
        };
    };
    let name_end = line[..open]
        .iter()
        .rposition(|&byte| !is_space(byte))
        .map_or(0, |at| at + 1);
    let close = line[open + 1..]
        .iter()
        .position(|&byte| byte == b'>')
        .map_or(line.len(), |at| open + 1 + at);
    let email = &line[open + 1..close];
    let last = line.iter().rposition(|&byte| byte == b'>').unwrap_or(close);
    let date = (|| {
        let mut at = last + 1;
        while at < line.len() && is_space(line[at]) {
            at += 1;
        }
        let start = at;
        while at < line.len() && line[at].is_ascii_digit() {
            at += 1;
        }
        let digits = &line[start..at];
        if digits.is_empty() {
            return None;
        }
        while at < line.len() && is_space(line[at]) {
            at += 1;
        }
        let sign = *line.get(at)?;
        if sign != b'+' && sign != b'-' {
            return None;
        }
        let tz_start = at + 1;
        let mut end = tz_start;
        while end < line.len() && line[end].is_ascii_digit() {
            end += 1;
        }
        if end == tz_start {
            return None;
        }
        let seconds = std::str::from_utf8(digits).ok()?.parse().ok()?;
        let tz: i32 = std::str::from_utf8(&line[tz_start..end])
            .ok()?
            .parse()
            .ok()?;
        Some((digits, seconds, if sign == b'-' { -tz } else { tz }))
    })();
    Ident {
        name: &line[..name_end],
        email,
        date,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum DateStyle {
    Normal,
    Iso,
    IsoStrict,
    Short,
    Unix,
}

struct Civil {
    year: i64,
    month: u32,
    day: u32,
    weekday: usize,
    hour: i64,
    minute: i64,
    second: i64,
}

fn civil(seconds: i64, tz: i32) -> Civil {
    let offset = i64::from(tz / 100) * 3600 + i64::from(tz % 100) * 60;
    let local = seconds + offset;
    let days = local.div_euclid(86_400);
    let rem = local.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    Civil {
        year,
        month: u32::try_from(month).unwrap_or(1),
        day: u32::try_from(day).unwrap_or(1),
        weekday: usize::try_from((days + 4).rem_euclid(7)).unwrap_or(0),
        hour: rem / 3600,
        minute: rem % 3600 / 60,
        second: rem % 60,
    }
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

pub(crate) fn date(ident: &Ident<'_>, style: DateStyle) -> String {
    let Some((digits, seconds, tz)) = ident.date else {
        return String::new();
    };
    if let DateStyle::Unix = style {
        return String::from_utf8_lossy(digits).into_owned();
    }
    let c = civil(seconds, tz);
    match style {
        DateStyle::Normal => format!(
            "{} {} {} {:02}:{:02}:{:02} {} {}",
            WEEKDAYS[c.weekday],
            MONTHS[(c.month - 1) as usize],
            c.day,
            c.hour,
            c.minute,
            c.second,
            c.year,
            tz_text(tz)
        ),
        DateStyle::Iso => format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {}",
            c.year,
            c.month,
            c.day,
            c.hour,
            c.minute,
            c.second,
            tz_text(tz)
        ),
        DateStyle::IsoStrict => {
            let zone = if tz == 0 {
                "Z".to_owned()
            } else {
                let sign = if tz >= 0 { '+' } else { '-' };
                format!("{sign}{:02}:{:02}", tz.abs() / 100, tz.abs() % 100)
            };
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{zone}",
                c.year, c.month, c.day, c.hour, c.minute, c.second
            )
        }
        DateStyle::Short => format!("{:04}-{:02}-{:02}", c.year, c.month, c.day),
        DateStyle::Unix => unreachable!("handled above"),
    }
}

fn tz_text(tz: i32) -> String {
    format!("{}{:04}", if tz < 0 { '-' } else { '+' }, tz.abs())
}

fn one_line(message: &[u8]) -> usize {
    message
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(message.len(), |at| at + 1)
}

fn trimmed(line: &[u8]) -> (usize, bool) {
    let mut len = line.len();
    while len > 0 && is_space(line[len - 1]) {
        len -= 1;
    }
    (len, len == 0)
}

pub(crate) fn skip_blank_lines(mut message: &[u8]) -> &[u8] {
    loop {
        let len = one_line(message);
        if len == 0 || !trimmed(&message[..len]).1 {
            return message;
        }
        message = &message[len..];
    }
}

pub(crate) fn subject<'a>(mut message: &'a [u8], separator: &[u8], out: &mut Vec<u8>) -> &'a [u8] {
    let mut first = true;
    loop {
        let len = one_line(message);
        let line = &message[..len];
        message = &message[len..];
        let (kept, blank) = trimmed(line);
        if len == 0 || blank {
            return message;
        }
        if !first {
            out.extend_from_slice(separator);
        }
        out.extend_from_slice(&line[..kept]);
        first = false;
    }
}

/// The values `--date` takes.
pub(crate) fn date_style(value: &str) -> Option<DateStyle> {
    Some(match value {
        "short" => DateStyle::Short,
        "iso" => DateStyle::Iso,
        "iso-strict" => DateStyle::IsoStrict,
        _ => return None,
    })
}

#[derive(Clone)]
pub(crate) enum Pretty {
    Oneline,
    Short,
    Medium,
    Full,
    Fuller,
    User {
        format: Vec<u8>,
        terminator: bool,
        decorate: bool,
    },
}

impl Pretty {
    pub(crate) fn parse(value: &str) -> Result<Self, GitError> {
        Ok(match value {
            "oneline" => Self::Oneline,
            "short" => Self::Short,
            "medium" => Self::Medium,
            "full" => Self::Full,
            "fuller" => Self::Fuller,
            _ => {
                let (format, terminator) = if let Some(format) = value.strip_prefix("format:") {
                    (format, false)
                } else if let Some(format) = value.strip_prefix("tformat:") {
                    (format, true)
                } else if value.is_empty() || value.contains('%') {
                    (value, true)
                } else {
                    return Err(GitError::unsupported(format!(
                        "error: --pretty={value} is not supported by this provider; it prints oneline, short, medium, full, fuller, format: and tformat:"
                    )));
                };
                let format = format.as_bytes();
                let mut decorate = false;
                let mut at = 0;
                while at < format.len() {
                    if format[at] == b'%' {
                        let (len, field) = placeholder(&format[at + 1..])?;
                        decorate |= matches!(field, Field::Decorations | Field::DecorationsBare);
                        at += 1 + len;
                    } else {
                        at += 1;
                    }
                }
                Self::User {
                    format: format.to_vec(),
                    terminator,
                    decorate,
                }
            }
        })
    }

    pub(crate) const fn terminates(&self) -> bool {
        match self {
            Self::Oneline => true,
            Self::User { terminator, .. } => *terminator,
            _ => false,
        }
    }

    /// An empty format, as in `--format=`: no message, and no line for one.
    pub(crate) const fn is_empty(&self) -> bool {
        matches!(self, Self::User { format, .. } if format.is_empty())
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Field {
    Literal(u8),
    Hex(u8),
    Hash,
    HashAbbrev,
    Tree,
    TreeAbbrev,
    Parents,
    ParentsAbbrev,
    Decorations,
    DecorationsBare,
    Name(bool),
    Email(bool),
    /// `None` is `%ad`, in the style `--date` names.
    Date(bool, Option<DateStyle>),
    Subject,
    Body,
    Raw,
    Newline,
    Verbatim,
}

pub(crate) fn placeholder(rest: &[u8]) -> Result<(usize, Field), GitError> {
    let refuse = |name: &[u8]| {
        Err(GitError::unsupported(format!(
            "error: the format placeholder %{} is not supported by this provider; it takes %H %h %T %t %P %p %D %d %s %b %B %n %% %xNN, and %an %ae %ad %at %ai %aI %as, the same for the committer as %cn",
            String::from_utf8_lossy(name)
        )))
    };
    let Some(&first) = rest.first() else {
        return Ok((0, Field::Verbatim));
    };
    let field = match first {
        b'%' => Field::Literal(b'%'),
        b'n' => Field::Newline,
        b'H' => Field::Hash,
        b'h' => Field::HashAbbrev,
        b'T' => Field::Tree,
        b't' => Field::TreeAbbrev,
        b'P' => Field::Parents,
        b'p' => Field::ParentsAbbrev,
        b'D' => Field::DecorationsBare,
        b'd' => Field::Decorations,
        b's' => Field::Subject,
        b'b' => Field::Body,
        b'B' => Field::Raw,
        b'x' => {
            let hex = rest.get(1..3).and_then(|pair| {
                std::str::from_utf8(pair)
                    .ok()
                    .and_then(|text| u8::from_str_radix(text, 16).ok())
            });
            return Ok(hex.map_or((0, Field::Verbatim), |byte| (3, Field::Hex(byte))));
        }
        b'a' | b'c' => {
            let author = first == b'a';
            let field = match rest.get(1) {
                Some(b'n' | b'N') => Field::Name(author),
                Some(b'e' | b'E') => Field::Email(author),
                Some(b'd') => Field::Date(author, None),
                Some(b'i') => Field::Date(author, Some(DateStyle::Iso)),
                Some(b'I') => Field::Date(author, Some(DateStyle::IsoStrict)),
                Some(b's') => Field::Date(author, Some(DateStyle::Short)),
                Some(b't') => Field::Date(author, Some(DateStyle::Unix)),
                Some(_) => return refuse(&rest[..2]),
                None => return Ok((0, Field::Verbatim)),
            };
            return Ok((2, field));
        }
        b'C' | b'e' | b'f' | b'g' | b'G' | b'N' | b'm' | b'w' | b'(' | b'<' | b'>' | b'-'
        | b'+' | b' ' | b'S' | b'k' | b'K' | b'r' | b'l' | b'L' | b'M' => {
            return refuse(&rest[..1]);
        }
        _ => return Ok((0, Field::Verbatim)),
    };
    Ok((1, field))
}

pub(crate) fn indent_line(line: &[u8], expand: bool, out: &mut Vec<u8>) {
    out.extend_from_slice(b"    ");
    if !expand {
        out.extend_from_slice(line);
        return;
    }
    let mut rest = line;
    while let Some(tab) = rest.iter().position(|&byte| byte == b'\t') {
        let Some(width) = display_width(&rest[..tab]) else {
            break;
        };
        out.extend_from_slice(&rest[..tab]);
        out.extend(std::iter::repeat_n(b' ', 8 - width % 8));
        rest = &rest[tab + 1..];
    }
    out.extend_from_slice(rest);
}

fn display_width(text: &[u8]) -> Option<usize> {
    let text = std::str::from_utf8(text).ok()?;
    let mut width = 0;
    for ch in text.chars() {
        let code = u32::from(ch);
        width += match code {
            0..0x20 | 0x7f..0xa0 => return None,
            0x300..0x370 | 0x200b..0x2010 => 0,
            0x1100..0x1160
            | 0x2e80..0xa4d0
            | 0xac00..0xd7a4
            | 0xf900..0xfb00
            | 0xfe30..0xfe50
            | 0xff00..0xff61
            | 0xffe0..0xffe7
            | 0x1f300..0x1f650
            | 0x1f900..0x1fa00
            | 0x20000..0x3fffe => 2,
            _ => 1,
        };
    }
    Some(width)
}

pub(crate) fn remainder(message: &[u8], stop_at_blank: bool, expand: bool, out: &mut Vec<u8>) {
    let mut message = message;
    let mut first = true;
    loop {
        let len = one_line(message);
        if len == 0 {
            return;
        }
        let line = &message[..len];
        message = &message[len..];
        let (kept, blank) = trimmed(line);
        if blank {
            if first {
                continue;
            }
            if stop_at_blank {
                return;
            }
        }
        first = false;
        indent_line(&line[..kept], expand, out);
        out.push(b'\n');
    }
}

pub(crate) fn rtrim(out: &mut Vec<u8>, from: usize) {
    while out.len() > from && is_space(out[out.len() - 1]) {
        out.pop();
    }
}

use gix_imara_diff::{Algorithm, Diff, InternedInput, sources::byte_lines};

use crate::diff::{self, Change, Renames};
use crate::error::GitError;
use crate::format::is_space;
use crate::odb::Odb;
use crate::pool::Pool;
use crate::run::Out;

/// Git's default `conflict-marker-size`.
const MARKER: usize = 7;

/// `diff --check`: what native git's default `core.whitespace` finds wrong in the added lines,
/// and conflict markers left in them. It fails when there is any.
pub(crate) fn check<P: Pool>(
    odb: &mut Odb<'_, P>,
    changes: &[Change],
    renames: Renames,
    out: &mut Out,
) -> Result<(), GitError> {
    let before = out.bytes.len();
    for change in changes {
        // A deleted file adds nothing, and neither does one that only moved.
        if change.new.is_none() || change.old.map(|old| old.id) == change.new.map(|new| new.id) {
            continue;
        }
        let new = renames.noted(diff::content(odb, change.new))?;
        // Only the new side counts: lines added to what was binary are checked.
        if diff::is_binary(&new) {
            continue;
        }
        let old = renames.noted(diff::content(odb, change.old))?;
        file(&change.path, &old, &new, out)?;
    }
    if out.bytes.len() > before {
        return Err(GitError::check());
    }
    Ok(())
}

fn file(path: &[u8], old: &[u8], new: &[u8], out: &mut Out) -> Result<(), GitError> {
    // Native git names the file as it is, unquoted.
    let mut say = |line: usize, what: &str, text: &[u8]| {
        out.put(&[path, format!(":{line}: {what}\n").as_bytes(), text].concat())
    };
    let input = InternedInput::new(byte_lines(old), byte_lines(new));
    let mut diff = Diff::compute(Algorithm::Myers, &input);
    // Native git leaves its indent heuristic out here, which moves where a hunk lands.
    diff.postprocess_no_heuristic(&input);
    for hunk in diff.hunks() {
        for at in hunk.after {
            let at = at as usize;
            let line = input.interner[input.after[at]];
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            if is_conflict_marker(line) {
                say(at + 1, "leftover conflict marker", b"")?;
            }
            let what = match (ends_blank(line), tab_after_space(line)) {
                (true, true) => "trailing whitespace, space before tab in indent.",
                (true, false) => "trailing whitespace.",
                (false, true) => "space before tab in indent.",
                (false, false) => continue,
            };
            say(at + 1, what, &[b"+", line, b"\n"].concat())?;
        }
    }
    let blank = blank_at_end(new);
    if blank > blank_at_end(old) {
        let lines = byte_lines(new).count();
        say(lines - blank + 1, "new blank line at EOF.", b"")?;
    }
    Ok(())
}

fn is_conflict_marker(line: &[u8]) -> bool {
    let Some((marker, rest)) = line.split_at_checked(MARKER) else {
        return false;
    };
    let ended = match marker[0] {
        // These two name a side after a space.
        b'<' | b'>' => rest.first() == Some(&b' '),
        b'=' | b'|' => rest.first().is_none_or(|&byte| is_space(byte)),
        _ => false,
    };
    ended && marker.iter().all(|&byte| byte == marker[0])
}

fn ends_blank(line: &[u8]) -> bool {
    line.last().is_some_and(|&byte| is_space(byte))
}

/// Whether a space comes right before a tab in the indent of a line, blank ends aside.
fn tab_after_space(line: &[u8]) -> bool {
    let end = line
        .iter()
        .rposition(|&byte| !is_space(byte))
        .map_or(0, |at| at + 1);
    let indent = line[..end]
        .iter()
        .take_while(|&&byte| byte == b' ' || byte == b'\t')
        .count();
    line[..indent].windows(2).any(|pair| pair == b" \t")
}

/// The blank lines a file ends with, as native git counts them: when only one byte is left at the
/// top of the file, it isn't looked at.
fn blank_at_end(text: &[u8]) -> usize {
    let mut rest = text.strip_suffix(b"\n").unwrap_or(text);
    let mut count = 0;
    while rest.len() > 1 {
        let start = rest
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |at| at + 1);
        if !rest[start..].iter().copied().all(is_space) {
            break;
        }
        count += 1;
        rest = &rest[..start.saturating_sub(1)];
    }
    count
}

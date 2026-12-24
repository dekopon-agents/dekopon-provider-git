//! `--stat` as native git prints it when it isn't writing to a terminal, 80 columns wide.

use crate::error::GitError;
use crate::run::Out;

const WIDTH: usize = 80;
/// What a row spends outside the name, the number and the bar: ` name | 12 +++` and a last column.
const FRAME: usize = 6;
/// The bar's share when a row is too wide: three eighths of it, frame and number included.
const BAR_SHARE: usize = WIDTH * 3 / 8;

/// How much one file changed.
pub(crate) enum Size {
    Lines {
        added: u32,
        deleted: u32,
    },
    Binary {
        old: usize,
        new: usize,
    },
    /// A binary file with the same bytes on both sides: a move or a mode change.
    SameBinary,
}

/// One file's row: its name as `--numstat` prints it, so quoted names are ASCII and a byte is a
/// column.
pub(crate) struct Row {
    pub(crate) name: Vec<u8>,
    pub(crate) size: Size,
}

/// The columns of the name, the number and the bar, and the change a full bar stands for.
struct Columns {
    name: usize,
    number: usize,
    bar: usize,
    most: usize,
}

impl Columns {
    fn of(rows: &[Row]) -> Self {
        let (mut name, mut number, mut most, mut text) = (0, 0, 0, 0);
        for row in rows {
            name = name.max(row.name.len());
            let bytes = match row.size {
                Size::Lines { added, deleted } => {
                    most = most.max(added as usize + deleted as usize);
                    continue;
                }
                Size::Binary { old, new } => digits(old) + digits(new),
                Size::SameBinary => 2,
            };
            number = "Bin".len();
            text = text.max(bytes + " ->  bytes".len());
        }
        number = number.max(digits(most));
        let mut bar = most.max(text);
        let room = WIDTH - FRAME - number;
        if name + bar > room {
            bar = bar.min(BAR_SHARE - FRAME - number);
            name = name.min(room - bar);
            bar = room - name;
        }
        Self {
            name,
            number,
            bar,
            most,
        }
    }

    /// `count` as a length of bar, at least one column for any change at all.
    const fn scale(&self, count: usize) -> usize {
        if count == 0 {
            0
        } else {
            1 + count * (self.bar - 1) / self.most
        }
    }

    fn bar(&self, added: usize, deleted: usize) -> (usize, usize) {
        if self.most < self.bar {
            return (added, deleted);
        }
        let both = if added > 0 && deleted > 0 { 2 } else { 0 };
        let total = self.scale(added + deleted).max(both);
        if added < deleted {
            let added = self.scale(added);
            (added, total - added)
        } else {
            let deleted = self.scale(deleted);
            (total - deleted, deleted)
        }
    }

    /// The name in its column. One too long loses its start, up to a `/` if there is one.
    fn name(&self, name: &[u8]) -> Vec<u8> {
        let mut shown = Vec::with_capacity(self.name);
        if name.len() > self.name {
            let tail = &name[name.len() + "...".len() - self.name..];
            let slash = tail.iter().position(|&byte| byte == b'/').unwrap_or(0);
            shown.extend_from_slice(b"...");
            shown.extend_from_slice(&tail[slash..]);
        } else {
            shown.extend_from_slice(name);
        }
        shown.resize(self.name, b' ');
        shown
    }
}

const fn digits(number: usize) -> usize {
    match number.checked_ilog10() {
        Some(log) => log as usize + 1,
        None => 1,
    }
}

pub(crate) fn print(rows: &[Row], out: &mut Out) -> Result<(), GitError> {
    let columns = Columns::of(rows);
    let number = columns.number;
    let (mut insertions, mut deletions) = (0, 0);
    for row in rows {
        out.put(b" ")?;
        out.put(&columns.name(&row.name))?;
        let text = match row.size {
            Size::Lines { added, deleted } => {
                let (added, deleted) = (added as usize, deleted as usize);
                insertions += added;
                deletions += deleted;
                let (plus, minus) = columns.bar(added, deleted);
                let gap = if added + deleted > 0 { " " } else { "" };
                format!(
                    " | {:>number$}{gap}{}{}\n",
                    added + deleted,
                    "+".repeat(plus),
                    "-".repeat(minus)
                )
            }
            Size::Binary { old, new } => format!(" | {:>number$} {old} -> {new} bytes\n", "Bin"),
            Size::SameBinary => format!(" | {:>number$}\n", "Bin"),
        };
        out.put(text.as_bytes())?;
    }
    let plural = |count: usize| if count == 1 { "" } else { "s" };
    let files = rows.len();
    let mut total = format!(" {files} file{} changed", plural(files));
    if insertions > 0 || deletions == 0 {
        total.push_str(&format!(
            ", {insertions} insertion{}(+)",
            plural(insertions)
        ));
    }
    if deletions > 0 || insertions == 0 {
        total.push_str(&format!(", {deletions} deletion{}(-)", plural(deletions)));
    }
    total.push('\n');
    out.put(total.as_bytes())
}

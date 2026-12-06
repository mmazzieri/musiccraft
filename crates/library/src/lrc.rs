//! Timed lyrics: the LRC text format (`[mm:ss.xx]` before each line) and the lines of an ID3
//! `SYLT` frame, turned into one list of lines with the time each one starts.
//!
//! Everything read here comes from files the person did not write: sizes and counts are capped,
//! numbers are checked, and nothing panics.

use serde::{Deserialize, Serialize};

/// At most this much LRC text is read.
pub const MAX_TEXT: usize = 256 * 1024;
/// At most this many timed lines are kept.
pub const MAX_LINES: usize = 5000;
/// At most this many characters of one line are kept.
const MAX_LINE_CHARS: usize = 500;
/// At most this many bytes of one line are read before word times are taken out of it: enough
/// for a full line with a time before every character.
const MAX_RAW_LINE: usize = 16 * 1024;
/// Times past this are not believed: no song lasts ten hours.
const MAX_MS: u64 = 10 * 60 * 60 * 1000;

/// One line of timed lyrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    /// When the line starts, in milliseconds from the start of the song.
    pub ms: u64,
    pub text: String,
}

/// The timed lines of LRC text, in order of time; empty when the text has no timed line.
/// A line with several times appears once for each. `[offset:±ms]` moves every line: a positive
/// offset shows the lines sooner, as the format says.
pub fn parse(text: &str) -> Vec<Line> {
    let text = cut(text, MAX_TEXT);
    let mut offset: i64 = 0;
    let mut lines = Vec::new();
    for raw in text.lines() {
        let mut rest = raw.trim_start_matches('\u{feff}').trim();
        let mut times = Vec::new();
        while let Some(inner) = rest.strip_prefix('[') {
            let Some(end) = inner.find(']') else { break };
            let tag = inner.get(..end).unwrap_or("");
            rest = inner.get(end + 1..).unwrap_or("").trim_start();
            if let Some(ms) = timestamp(tag) {
                times.push(ms);
            } else if let Some(value) = tag.strip_prefix("offset:") {
                offset = value.trim().parse::<i64>().unwrap_or(0).clamp(-(MAX_MS as i64), MAX_MS as i64);
            }
        }
        if times.is_empty() {
            continue;
        }
        let words = clean(rest);
        for ms in times {
            if lines.len() >= MAX_LINES {
                break;
            }
            lines.push(Line { ms, text: words.clone() });
        }
    }
    for line in &mut lines {
        line.ms = line.ms.saturating_add_signed(-offset).min(MAX_MS);
    }
    lines.sort_by_key(|l| l.ms);
    lines
}

/// The lines of an ID3 `SYLT` frame whose times are milliseconds, in order of time. Each piece
/// of text in such a frame may be a whole line or a syllable: pieces that do not start a new line
/// (no line break at their start) are joined to the line before.
pub fn from_pieces(pieces: &[(u32, String)]) -> Vec<Line> {
    let mut lines: Vec<Line> = Vec::new();
    // Every piece so far was a whole line: a frame of lines with no line breaks in it.
    let mut whole = true;
    for (ms, piece) in pieces.iter().take(MAX_LINES * 8) {
        let starts = piece.starts_with(['\n', '\r']) || lines.is_empty();
        let words = piece.trim_matches(['\n', '\r', '\0']);
        whole = whole && looks_whole(words);
        if starts || whole {
            if lines.len() >= MAX_LINES {
                break;
            }
            // The line before is whole now: cleaned at once, so only one raw line is held.
            if let Some(last) = lines.last_mut() {
                last.text = clean(&last.text);
            }
            lines.push(Line { ms: u64::from(*ms).min(MAX_MS), text: cut(words, MAX_RAW_LINE).to_owned() });
        } else if let Some(last) = lines.last_mut()
            && last.text.len() < MAX_RAW_LINE
        {
            // Joined as they are, spaces included: the line is cleaned once it is whole.
            let room = MAX_RAW_LINE.saturating_sub(last.text.len());
            last.text.push_str(cut(piece.trim_matches(['\n', '\r', '\0']), room));
        }
    }
    if let Some(last) = lines.last_mut() {
        last.text = clean(&last.text);
    }
    lines.sort_by_key(|l| l.ms);
    lines
}

/// The line playing at `ms`: the last one that has started. None before the first.
pub fn current(lines: &[Line], ms: u64) -> Option<usize> {
    lines.partition_point(|l| l.ms <= ms).checked_sub(1)
}

/// `mm:ss`, `mm:ss.x…` or `mm:ss:xx`, in milliseconds.
fn timestamp(tag: &str) -> Option<u64> {
    let (min, rest) = tag.split_once(':')?;
    let (sec, frac) = match rest.split_once(['.', ':']) {
        Some((s, f)) => (s, f),
        None => (rest, ""),
    };
    let digits = |s: &str, most: usize| !s.is_empty() && s.len() <= most && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(min.trim(), 4) || !digits(sec, 2) || !(frac.is_empty() || digits(frac, 3)) {
        return None;
    }
    let min: u64 = min.trim().parse().ok()?;
    let sec: u64 = sec.parse().ok()?;
    if sec >= 60 {
        return None;
    }
    // Hundredths in most files, thousandths in some, tenths in a few.
    let frac_ms = match frac.len() {
        0 => 0,
        1 => frac.parse::<u64>().ok()? * 100,
        2 => frac.parse::<u64>().ok()? * 10,
        _ => frac.parse::<u64>().ok()?,
    };
    let ms = min.checked_mul(60_000)?.checked_add(sec * 1000)?.checked_add(frac_ms)?;
    (ms <= MAX_MS).then_some(ms)
}

/// A line's words without the times of single words (`<mm:ss.xx>`, enhanced LRC), trimmed and
/// cut to a reasonable length.
fn clean(words: &str) -> String {
    // The raw line is capped, and each byte is looked at a bounded number of times (the search for
    // `>` looks only a few bytes ahead), so the work stays linear.
    let mut out = String::new();
    let mut rest = cut(words, MAX_RAW_LINE);
    while let Some(start) = rest.find('<') {
        out.push_str(rest.get(..start).unwrap_or(""));
        let after = rest.get(start + 1..).unwrap_or("");
        // A word's time is short: `mmmm:ss.xxx` at most.
        match cut(after, 12).find('>') {
            Some(end) if timestamp(after.get(..end).unwrap_or("")).is_some() => {
                rest = after.get(end + 1..).unwrap_or("");
            }
            _ => {
                out.push('<');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    let out: String = out.split_whitespace().collect::<Vec<_>>().join(" ");
    out.chars().take(MAX_LINE_CHARS).collect()
}

/// A piece that reads as a whole line rather than a syllable: it has a space in it.
fn looks_whole(text: &str) -> bool {
    text.trim().contains(' ')
}

/// The text up to `most` bytes, cut at a character boundary.
fn cut(text: &str, most: usize) -> &str {
    let mut end = text.len().min(most);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.get(..end).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(lines: &[Line]) -> Vec<(u64, &str)> {
        lines.iter().map(|l| (l.ms, l.text.as_str())).collect()
    }

    /// Times in the usual forms, a line with two times, an offset, word times and the lines
    /// that are not lyrics.
    #[test]
    fn lrc_text_becomes_timed_lines() {
        let text = "[ar:Ada Verdi]\n[ti:Prova]\n[offset:+500]\n\
                    [00:12.50]Prima riga\n\
                    [00:05.00][01:05.00]Ritornello\n\
                    [00:20.123]<00:20.123>Una <00:21.00>parola\n\
                    junk line\n[aa:bb]not timed\n[00:61.00]bad seconds\n[00:30]\n";
        let lines = parse(text);
        assert_eq!(
            texts(&lines),
            [(4500, "Ritornello"), (12000, "Prima riga"), (19623, "Una parola"), (29500, ""), (64500, "Ritornello")]
        );
    }

    /// Hostile text: huge numbers, no closing bracket, a flood of times, odd characters.
    #[test]
    fn hostile_lrc_never_panics_and_stays_bounded() {
        assert!(parse("[99999999999:00.00]x\n[00:01.00").is_empty());
        assert!(parse("[offset:-999999999999999999999]\n[00:01]à").iter().all(|l| l.ms <= MAX_MS));
        let flood = "[00:01.00]".repeat(MAX_LINES * 2) + "x";
        assert_eq!(parse(&flood).len(), MAX_LINES);
        let long = format!("[00:01]{}", "é".repeat(10_000));
        assert!(parse(&long)[0].text.chars().count() <= MAX_LINE_CHARS);
        assert!(parse("[\u{301}:\u{301}]x\n[:]\n[0:]\n[:0]").is_empty());
        // A flood of `<` with no `>` is cut before it is searched.
        let opens = from_pieces(&[(0, "<".repeat(1 << 20))]);
        assert!(opens[0].text.chars().count() <= MAX_LINE_CHARS);
        // The limit counts the words, not their times.
        let timed = parse(&format!("[00:00]{}", "<00:01.00>a".repeat(300)));
        assert_eq!(timed[0].text, "a".repeat(300));
        let spaced = parse(&format!("[00:00]{}", "a         <00:01.00>".repeat(250)));
        assert!(!spaced[0].text.contains('<'));
    }

    /// A SYLT frame with whole lines, and one with syllables joined back into lines.
    #[test]
    fn sylt_pieces_become_lines() {
        let whole = [(1000, "Prima riga".to_owned()), (3000, "\nSeconda riga".to_owned())];
        assert_eq!(texts(&from_pieces(&whole)), [(1000, "Prima riga"), (3000, "Seconda riga")]);
        let syllables =
            [(1000, "Can".to_owned()), (1200, "zo".to_owned()), (1400, "ne".to_owned()), (2000, "\nAl".to_owned())];
        assert_eq!(texts(&from_pieces(&syllables)), [(1000, "Canzone"), (2000, "Al")]);
        let words = [(1000, "Hel".to_owned()), (1200, "lo ".to_owned()), (1400, "world".to_owned())];
        assert_eq!(texts(&from_pieces(&words)), [(1000, "Hello world")]);
    }

    /// The current line is the last one that has started.
    #[test]
    fn the_current_line_follows_the_position() {
        let lines = parse("[00:01]a\n[00:05]b\n[00:09]c");
        assert_eq!(current(&lines, 0), None);
        assert_eq!(current(&lines, 1000), Some(0));
        assert_eq!(current(&lines, 8999), Some(1));
        assert_eq!(current(&lines, 600_000), Some(2));
        assert_eq!(current(&[], 5), None);
    }
}

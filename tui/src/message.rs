//! A message to an agent, made of typed and pasted parts. Claude Code marks
//! pasted text for its model, so orchestra has to know which is which.

/// Around each pasted part in `Message`'s string form. `clean` removes
/// control characters from every text, so no text can contain them.
const PASTE_START: char = '\u{2}';
const PASTE_END: char = '\u{3}';

/// The tags Claude Code's transcript puts around a paste, up to the id.
const TAG_OPEN: &str = "<pasted_content id=\"";
const TAG_CLOSE: &str = "</pasted_content id=\"";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub text: String,
    pub pasted: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Message {
    parts: Vec<Part>,
}

/// `text` with `\n` line breaks, spaces for tabs and no other control
/// characters: an escape sequence inside a paste could end the paste early.
fn clean(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "    ")
        .chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

impl Message {
    fn push(&mut self, text: &str, pasted: bool) {
        let text = clean(text);
        if text.is_empty() {
            return;
        }
        match self.parts.last_mut() {
            Some(last) if !pasted && !last.pasted => last.text.push_str(&text),
            _ => self.parts.push(Part { text, pasted }),
        }
    }

    pub fn typed(text: &str) -> Message {
        Message::from_parts([(text.to_string(), false)])
    }

    pub fn pasted(text: &str) -> Message {
        Message::from_parts([(text.to_string(), true)])
    }

    /// From `(text, pasted)` pairs.
    pub fn from_parts(parts: impl IntoIterator<Item = (String, bool)>) -> Message {
        let mut out = Message::default();
        for (text, pasted) in parts {
            out.push(&text, pasted);
        }
        out
    }

    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    /// Nothing but whitespace.
    pub fn is_empty(&self) -> bool {
        self.plain().trim().is_empty()
    }

    /// Without the whitespace around the whole message.
    pub fn trimmed(mut self) -> Message {
        while let Some(first) = self.parts.first_mut() {
            first.text = first.text.trim_start().to_string();
            if !first.text.is_empty() {
                break;
            }
            self.parts.remove(0);
        }
        while let Some(last) = self.parts.last_mut() {
            last.text.truncate(last.text.trim_end().len());
            if !last.text.is_empty() {
                break;
            }
            self.parts.pop();
        }
        self
    }

    /// The whole text, without saying what was pasted.
    pub fn plain(&self) -> String {
        self.parts.iter().map(|p| p.text.as_str()).collect()
    }

    /// One string that keeps what was pasted; `decode` reads it back.
    pub fn encode(&self) -> String {
        let mut out = String::new();
        for p in &self.parts {
            if p.pasted {
                out.push(PASTE_START);
                out.push_str(&p.text);
                out.push(PASTE_END);
            } else {
                out.push_str(&p.text);
            }
        }
        out
    }

    pub fn decode(s: &str) -> Message {
        let mut out = Message::default();
        let mut rest = s;
        while let Some(at) = rest.find(PASTE_START) {
            out.push(&rest[..at], false);
            let paste = &rest[at + PASTE_START.len_utf8()..];
            let end = paste.find(PASTE_END).unwrap_or(paste.len());
            out.push(&paste[..end], true);
            rest = paste[end..].strip_prefix(PASTE_END).unwrap_or("");
        }
        out.push(rest, false);
        out
    }

    /// The messages as one, each on a new line.
    pub fn join(messages: &[Message]) -> Message {
        let mut out = Message::default();
        for (i, m) in messages.iter().enumerate() {
            if i > 0 {
                out.push("\n", false);
            }
            for p in &m.parts {
                out.push(&p.text, p.pasted);
            }
        }
        out
    }

    /// What an input box with paste tokens stands for (see `box_parts`).
    pub fn from_box(input: &str, pastes: &[String]) -> Message {
        let parts = box_parts(input, pastes).into_iter();
        Message::from_parts(parts.map(|(t, pasted)| (t.to_string(), pasted)))
    }

    /// The text for an input box: each pasted part goes on `pastes` and
    /// shows as its token.
    pub fn to_box(&self, pastes: &mut Vec<String>) -> String {
        let mut out = String::new();
        for p in &self.parts {
            if p.pasted {
                pastes.push(p.text.clone());
                out.push_str(&paste_token(pastes.len(), &p.text));
            } else {
                out.push_str(&p.text);
            }
        }
        out
    }

    /// A user message as Claude Code's transcript records it: each paste
    /// between tags on lines of their own, with `\n\n` in front and `\n`
    /// after. Those are missing where the caller trimmed the text.
    pub fn from_transcript(text: &str) -> Message {
        let mut out = Message::default();
        let mut rest = text;
        let mut from = 0;
        while let Some(at) = rest[from..].find(TAG_OPEN).map(|i| i + from) {
            let Some((paste, after)) = tagged_paste(&rest[at..]) else {
                // No matching end: ordinary text.
                from = at + TAG_OPEN.len();
                continue;
            };
            let before = &rest[..at];
            out.push(before.strip_suffix("\n\n").unwrap_or(before), false);
            out.push(paste, true);
            rest = after.strip_prefix('\n').unwrap_or(after);
            from = 0;
        }
        out.push(rest, false);
        out
    }
}

/// An input box's text as `(text, pasted)`, unchanged, with each token
/// replaced by what it stands for. Text inside a paste is never scanned, so a
/// token someone pasted stays as it is.
pub fn box_parts<'a>(input: &'a str, pastes: &'a [String]) -> Vec<(&'a str, bool)> {
    let tokens: Vec<(String, &str)> = pastes
        .iter()
        .enumerate()
        .map(|(i, text)| (paste_token(i + 1, text), text.as_str()))
        .collect();
    let mut out = Vec::new();
    let mut rest = input;
    while let Some((at, token, text)) = tokens
        .iter()
        .filter_map(|(token, text)| Some((rest.find(token.as_str())?, token, *text)))
        .min_by_key(|(at, _, _)| *at)
    {
        out.push((&rest[..at], false));
        out.push((text, true));
        rest = &rest[at + token.len()..];
    }
    out.push((rest, false));
    out
}

/// The paste that `text` starts with, and what follows its end tag.
fn tagged_paste(text: &str) -> Option<(&str, &str)> {
    let (id, body) = text.strip_prefix(TAG_OPEN)?.split_once('"')?;
    let body = body.strip_prefix(">\n")?;
    body.split_once(&format!("\n{TAG_CLOSE}{id}\">"))
}

/// `text` without Claude Code's paste tags and nothing else changed. For
/// comparing texts.
pub fn without_tags(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let after = rest
            .strip_prefix(TAG_OPEN)
            .or_else(|| rest.strip_prefix(TAG_CLOSE))
            .and_then(|t| t.split_once('"'))
            .and_then(|(_, t)| t.strip_prefix('>'));
        match after {
            Some(after) => rest = after,
            None => {
                out.push('<');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// How a paste shows in an input box, e.g. `[Pasted text #1 +12 lines]`.
pub fn paste_token(n: usize, text: &str) -> String {
    let lines = text.lines().count();
    if lines > 1 {
        format!("[Pasted text #{n} +{lines} lines]")
    } else {
        format!("[Pasted text #{n}, {} chars]", text.chars().count())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(parts: &[(&str, bool)]) -> Message {
        Message::from_parts(parts.iter().map(|(t, p)| (t.to_string(), *p)))
    }

    #[test]
    fn clean_drops_control_characters() {
        assert_eq!(
            Message::pasted("a\r\nb\tc\u{1b}[201~d\u{2}\u{3}").plain(),
            "a\nb    c[201~d"
        );
    }

    #[test]
    fn encode_round_trips() {
        let m = message(&[("look: ", false), ("a\nb", true), (" ok", false)]);
        assert_eq!(m.parts().len(), 3);
        assert_eq!(Message::decode(&m.encode()), m);
        let two = message(&[("a", true), ("b", true)]);
        assert_eq!(Message::decode(&two.encode()), two);
        assert_eq!(Message::decode("hi"), Message::typed("hi"));
        assert_eq!(
            Message::decode("a\u{2}b"),
            message(&[("a", false), ("b", true)])
        );
    }

    #[test]
    fn box_round_trips() {
        let m = message(&[
            ("see ", false),
            ("x [Pasted text #2, 5 chars]\ny", true),
            (" and ", false),
            ("12345", true),
        ]);
        let mut pastes = Vec::new();
        let input = m.to_box(&mut pastes);
        assert_eq!(
            input,
            "see [Pasted text #1 +2 lines] and [Pasted text #2, 5 chars]"
        );
        assert_eq!(Message::from_box(&input, &pastes), m);
        let mut pastes = vec!["old".to_string()];
        assert_eq!(
            Message::pasted("a\nb").to_box(&mut pastes),
            "[Pasted text #2 +2 lines]"
        );
    }

    #[test]
    fn reads_claude_code_tags() {
        let tagged = "<pasted_content id=\"62b5\">\na\nb\n</pasted_content id=\"62b5\">";
        assert_eq!(
            Message::from_transcript(&format!("look:\n\n\n{tagged}\n\nthanks")),
            message(&[("look:\n", false), ("a\nb", true), ("\nthanks", false)])
        );
        assert_eq!(Message::from_transcript(tagged), Message::pasted("a\nb"));
        let open = "see <pasted_content id=\"1\">\nno end";
        assert_eq!(Message::from_transcript(open), Message::typed(open));
        assert_eq!(
            without_tags(&format!("a < b {tagged} c")),
            "a < b \na\nb\n c"
        );
    }

    #[test]
    fn trims_the_outer_parts_only() {
        let m = message(&[
            (" \n", false),
            (" a ", true),
            (" b ", false),
            ("c\n", true),
            ("\n", false),
        ]);
        assert_eq!(
            m.trimmed(),
            message(&[("a ", true), (" b ", false), ("c", true)])
        );
        assert!(message(&[(" ", true), ("\n", false)]).is_empty());
    }

    #[test]
    fn join_puts_messages_on_their_own_lines() {
        assert_eq!(
            Message::join(&[
                Message::typed("a"),
                Message::typed("b"),
                Message::pasted("c")
            ]),
            message(&[("a\nb\n", false), ("c", true)])
        );
    }
}

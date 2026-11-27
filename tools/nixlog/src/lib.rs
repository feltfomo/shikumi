//! what the gate and the benchmark harness's `cores record` read from Nix's
//! `--log-format internal-json` stderr: a build's start and stop, a message and a build's log line,
//! and how Nix prints the last two without internal-json. the lines are as Lix 2.95.4's
//! `JSONLogger` in `lix/libutil/logging.cc` writes them: `@nix ` and one JSON object, `"action"`
//! one of `start` (with `id`, `type` and a `fields` array), `stop` (with `id`), `result` (with
//! `id`, `type` and `fields`) and `msg` (with `msg`).

/// the build activity's type, `actBuild` in Lix 2.95.4's `lix/libutil/logging.hh`; its first
/// field is the derivation's path.
const ACT_BUILD: u64 = 105;

/// the build log line's result type, `resBuildLogLine` in the same file; its one field is the line.
const RESULT_LOG_LINE: u64 = 101;

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    BuildStart {
        id: u64,
        derivation: String,
    },
    Stop {
        id: u64,
    },
    Message(String),
    LogLine {
        id: u64,
        text: String,
    },
    /// an internal-json line nothing here times or shows, as Nix wouldn't have printed it.
    Other,
}

/// the event an `@nix` line holds, or `None` for any other line, or one that doesn't parse, so the
/// caller passes it on as it came.
pub fn event(line: &[u8]) -> Option<Event> {
    let json = line.strip_prefix(b"@nix ")?;
    let mut reader = Reader { bytes: json, at: 0 };
    let Value::Object(object) = reader.value(0)? else {
        return None;
    };
    reader.space();
    if reader.at != json.len() {
        return None;
    }
    let field = |name: &str| object.iter().find(|(key, _)| key == name).map(|(_, v)| v);
    let number = |name: &str| match field(name) {
        Some(Value::Number(n)) => *n,
        _ => None,
    };
    let first_text = || match field("fields") {
        Some(Value::Array(fields)) => match fields.first() {
            Some(Value::Text(text)) => Some(text.clone()),
            _ => None,
        },
        _ => None,
    };
    let Some(Value::Text(action)) = field("action") else {
        return None;
    };
    let event = match (action.as_str(), number("id"), number("type")) {
        ("start", Some(id), Some(ACT_BUILD)) => match first_text() {
            Some(derivation) => Event::BuildStart { id, derivation },
            None => Event::Other,
        },
        ("stop", Some(id), _) => Event::Stop { id },
        ("result", Some(id), Some(RESULT_LOG_LINE)) => match first_text() {
            Some(text) => Event::LogLine { id, text },
            None => Event::Other,
        },
        ("msg", _, _) => match field("msg") {
            Some(Value::Text(msg)) => Event::Message(msg.clone()),
            _ => Event::Other,
        },
        _ => Event::Other,
    };
    Some(event)
}

/// what Nix prints for `event` without internal-json, ending in a newline: a message as it is, a
/// build's log line under the name `running` gives its build, and nothing for a log line whose
/// build `running` doesn't know, or for any other event.
pub fn shown<'a>(event: &Event, running: impl FnOnce(u64) -> Option<&'a str>) -> Option<String> {
    match event {
        Event::Message(msg) => Some(format!("{msg}\n")),
        Event::LogLine { id, text } => running(*id).map(|name| format!("{name}> {text}\n")),
        Event::BuildStart { .. } | Event::Stop { .. } | Event::Other => None,
    }
}

/// a derivation's name as Nix prefixes its build log lines: the store path's name without its
/// hash or its `.drv`.
pub fn shown_name(derivation: &str) -> &str {
    let name = derivation.rsplit('/').next().unwrap_or(derivation);
    let name = name.split_once('-').map_or(name, |(_, rest)| rest);
    name.strip_suffix(".drv").unwrap_or(name)
}

/// a JSON value, kept only as far as an event reads it. a number is kept when it's an unsigned
/// integer, since activity ids pass 2^53 and a float would round them.
enum Value {
    Text(String),
    Number(Option<u64>),
    Array(Vec<Value>),
    Object(Vec<(String, Value)>),
    Other,
}

/// nesting past this is no line Nix writes; the bound keeps a corrupt line from exhausting the stack.
const DEPTH: usize = 16;

/// a JSON reader written here rather than taken from serde_json, because the gate's entry, which
/// builds this crate, is built at the host's budget before the gate starts, and serde's compile
/// would about double that build. it reads RFC 8259's grammar and refuses anything outside it.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> Option<()> {
        self.space();
        (self.peek()? == byte).then(|| self.at += 1)
    }

    fn value(&mut self, depth: usize) -> Option<Value> {
        if depth > DEPTH {
            return None;
        }
        self.space();
        match self.peek()? {
            b'"' => self.text().map(Value::Text),
            b'[' => {
                self.at += 1;
                let mut items = Vec::new();
                if self.eat(b']').is_some() {
                    return Some(Value::Array(items));
                }
                loop {
                    items.push(self.value(depth + 1)?);
                    if self.eat(b']').is_some() {
                        return Some(Value::Array(items));
                    }
                    self.eat(b',')?;
                }
            }
            b'{' => {
                self.at += 1;
                let mut entries = Vec::new();
                if self.eat(b'}').is_some() {
                    return Some(Value::Object(entries));
                }
                loop {
                    self.space();
                    let key = self.text()?;
                    self.eat(b':')?;
                    entries.push((key, self.value(depth + 1)?));
                    if self.eat(b'}').is_some() {
                        return Some(Value::Object(entries));
                    }
                    self.eat(b',')?;
                }
            }
            b't' => self.literal(b"true"),
            b'f' => self.literal(b"false"),
            b'n' => self.literal(b"null"),
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }

    fn literal(&mut self, word: &[u8]) -> Option<Value> {
        let rest = self.bytes.get(self.at..)?;
        rest.starts_with(word).then(|| {
            self.at += word.len();
            Value::Other
        })
    }

    fn number(&mut self) -> Option<Value> {
        let start = self.at;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        match self.peek()? {
            b'0' => self.at += 1,
            b'1'..=b'9' => self.digits(),
            _ => return None,
        }
        let integer = self.at;
        if self.peek() == Some(b'.') {
            self.at += 1;
            self.some_digits()?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            self.some_digits()?;
        }
        let whole = self.at == integer && self.bytes[start] != b'-';
        let unsigned = whole
            .then(|| {
                std::str::from_utf8(&self.bytes[start..integer])
                    .ok()?
                    .parse()
                    .ok()
            })
            .flatten();
        Some(Value::Number(unsigned))
    }

    fn digits(&mut self) {
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
    }

    fn some_digits(&mut self) -> Option<()> {
        let start = self.at;
        self.digits();
        (self.at > start).then_some(())
    }

    fn text(&mut self) -> Option<String> {
        if self.peek()? != b'"' {
            return None;
        }
        self.at += 1;
        let mut out = Vec::new();
        loop {
            let byte = self.peek()?;
            self.at += 1;
            match byte {
                b'"' => return Some(String::from_utf8_lossy(&out).into_owned()),
                b'\\' => {
                    let escaped = self.peek()?;
                    self.at += 1;
                    let plain = match escaped {
                        b'"' => b'"',
                        b'\\' => b'\\',
                        b'/' => b'/',
                        b'b' => 0x08,
                        b'f' => 0x0c,
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        b'u' => {
                            let c = self.unicode()?;
                            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                            continue;
                        }
                        _ => return None,
                    };
                    out.push(plain);
                }
                0x00..=0x1f => return None,
                _ => out.push(byte),
            }
        }
    }

    /// the character a `\u` escape names, past its `\u`, joining a surrogate pair's two escapes.
    fn unicode(&mut self) -> Option<char> {
        let high = self.hex4()?;
        if !(0xd800..0xdc00).contains(&high) {
            return char::from_u32(high);
        }
        if self.bytes.get(self.at..self.at + 2)? != b"\\u" {
            return None;
        }
        self.at += 2;
        let low = self.hex4()?;
        if !(0xdc00..0xe000).contains(&low) {
            return None;
        }
        char::from_u32(0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00))
    }

    fn hex4(&mut self) -> Option<u32> {
        let digits = std::str::from_utf8(self.bytes.get(self.at..self.at + 4)?).ok()?;
        let value = u32::from_str_radix(digits, 16).ok()?;
        // from_str_radix takes a leading sign, which JSON's four hex digits never have.
        if digits.starts_with(['+', '-']) {
            return None;
        }
        self.at += 4;
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // a build's start, its log line, its stop and a message, as Lix writes them; an id past 2^53
    // comes back whole.
    #[test]
    fn a_build_s_lines_and_a_message_are_read() {
        let start = br#"@nix {"action":"start","fields":["/nix/store/abc-nextest.drv","",1,1],"id":17365699533996346,"level":3,"parent":0,"text":"building '/nix/store/abc-nextest.drv'","type":105}"#;
        assert_eq!(
            event(start),
            Some(Event::BuildStart {
                id: 17365699533996346,
                derivation: "/nix/store/abc-nextest.drv".to_owned()
            })
        );
        let log = br#"@nix {"action":"result","fields":["test result: ok"],"id":7,"type":101}"#;
        assert_eq!(
            event(log),
            Some(Event::LogLine {
                id: 7,
                text: "test result: ok".to_owned()
            })
        );
        assert_eq!(
            event(b"@nix {\"action\":\"stop\",\"id\":7}\n"),
            Some(Event::Stop { id: 7 })
        );
        let msg = br#"@nix {"action":"msg","level":0,"msg":"error: builder failed"}"#;
        assert_eq!(
            event(msg),
            Some(Event::Message("error: builder failed".to_owned()))
        );
    }

    // every escape RFC 8259 names comes back as its character, a surrogate pair as one.
    #[test]
    fn escapes_come_back_as_their_characters() {
        let msg =
            br#"@nix {"action":"msg","msg":"a\"b\\c\/d\b\f\n\r\t\u00e9\ud83d\ude00\u001b[1m"}"#;
        assert_eq!(
            event(msg),
            Some(Event::Message(
                "a\"b\\c/d\u{8}\u{c}\n\r\t\u{e9}\u{1f600}\u{1b}[1m".to_owned()
            ))
        );
    }

    // a message and a running build's log line are shown as Nix prints them without internal-json;
    // a log line of a build nobody saw start, and every other event, isn't.
    #[test]
    fn messages_and_running_builds_log_lines_are_shown() {
        let message = Event::Message("error: builder failed".to_owned());
        assert_eq!(
            shown(&message, |_| None),
            Some("error: builder failed\n".to_owned())
        );
        let log = Event::LogLine {
            id: 7,
            text: "test result: ok".to_owned(),
        };
        assert_eq!(
            shown(&log, |id| (id == 7).then_some("nextest")),
            Some("nextest> test result: ok\n".to_owned())
        );
        assert_eq!(shown(&log, |_| None), None);
        for event in [
            Event::BuildStart {
                id: 7,
                derivation: "/nix/store/abc-nextest.drv".to_owned(),
            },
            Event::Stop { id: 7 },
            Event::Other,
        ] {
            assert_eq!(shown(&event, |_| Some("nextest")), None, "{event:?}");
        }
    }

    // a phase result, another activity's start and an unknown action are read but not used.
    #[test]
    fn lines_nothing_here_uses_are_other() {
        for line in [
            &br#"@nix {"action":"result","fields":["buildPhase"],"id":7,"type":104}"#[..],
            br#"@nix {"action":"start","fields":["/nix/store/x"],"id":8,"type":108}"#,
            br#"@nix {"action":"later","nested":{"a":[true,false,null,-1.5e3]}}"#,
        ] {
            assert_eq!(event(line), Some(Event::Other), "{line:?}");
        }
    }

    // a line that isn't internal-json, or is broken, is passed on as it came rather than lost.
    #[test]
    fn a_plain_or_broken_line_is_no_event() {
        for line in [
            &b"warning: Git tree is dirty\n"[..],
            b"@nix {\"action\":\"stop\",\"id\":7",
            b"@nix {\"action\":\"stop\",\"id\":7} trailing",
            b"@nix {\"action\":\"msg\",\"msg\":\"\\ud83d\"}",
            b"@nix {\"action\":\"msg\",\"msg\":\"\\u+0e9\"}",
            b"@nix {\"action\":\"msg\",\"msg\":\"tab\there\"}",
            b"@nix [1]",
        ] {
            assert_eq!(event(line), None, "{line:?}");
        }
        let deep = format!("@nix {}{}", "[".repeat(100), "]".repeat(100));
        assert_eq!(event(deep.as_bytes()), None);
    }

    #[test]
    fn a_derivation_s_shown_name_drops_its_hash_and_drv() {
        assert_eq!(
            shown_name("/nix/store/9xwwnwnsc5gzcl7rvl5dpifhm5rwrzd6-shikumi-binaries-0.1.0.drv"),
            "shikumi-binaries-0.1.0"
        );
    }
}

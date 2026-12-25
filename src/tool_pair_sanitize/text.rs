//! The repair of tool pairs on the text of a body, by the ranges that go or stay.
//!
//! The sample parses the body, prunes it and writes it again. A body of 45 MB is then several times in memory, for
//! every attempt of every request of the session, since the client sends the orphan again each time. What
//! `JSON.stringify` writes is the only spelling of its value, so for a body in that spelling, and clients send no
//! other, the sample's output is the text without the pruned ranges: the rest stays shared with the body as it came.

use std::collections::HashSet;
use std::ops::Range;

use bytes::Bytes;

use crate::js;
use crate::transport::Parts;

/// The text is not what `JSON.stringify` would write for its value, or is no JSON.
#[derive(Debug, PartialEq)]
pub(super) struct OtherSpelling;

/// The body without its orphans; `None` when it has none or may not be judged.
pub(super) fn repaired(body: &Bytes) -> Result<Option<Parts>, OtherSpelling> {
    let Some(read) = std::str::from_utf8(body).ok().and_then(|_| Conversation::read(body)) else {
        return Err(OtherSpelling);
    };
    // A thread continue carries only the turn's delta: the tool_use it answers is in the thread upstream, so
    // nothing in it is provably unpaired. A rejected continue is resent whole and repaired then.
    let Some((place, mut messages)) = read.messages.filter(|_| !read.continues_a_thread) else { return Ok(None) };
    if !prune_orphans(&mut messages) {
        return Ok(None);
    }
    let mut out = Writer { text: body, parts: Vec::new(), kept: 0..place.start + 1 };
    out.list(&messages, Writer::message);
    out.keep(place.end - 1..body.len());
    out.flush();
    Ok(Some(out.parts.into_iter().collect()))
}

// ── The conversation as ranges ───────────────────────────────

/// What of a body the pruning looks at.
#[derive(Default)]
struct Conversation<'a> {
    messages: Option<(Range<usize>, Vec<Message<'a>>)>,
    continues_a_thread: bool,
}

struct Message<'a> {
    place: Range<usize>,
    /// As it is written; `None` for one that is falsy or no scalar, which equals no other.
    role: Option<&'a [u8]>,
    content: Range<usize>,
    blocks: Blocks<'a>,
    /// Whether `blocks` is no longer what stands at `content`.
    edited: bool,
}

/// The content of a message, by its shape.
enum Blocks<'a> {
    List(Vec<Block<'a>>),
    Text,
    Other,
}

struct Block<'a> {
    place: Range<usize>,
    /// The place is a string, which is to become a text block.
    is_bare_text: bool,
    /// The id of a `tool_use`, and what a `tool_result` answers, as written.
    call: Option<&'a [u8]>,
    result: Option<&'a [u8]>,
}

impl<'a> Conversation<'a> {
    fn read(text: &'a [u8]) -> Option<Self> {
        let mut reader = Reader { text, at: 0, depth: 0 };
        let mut read = Self::default();
        if reader.peek()? == b'{' {
            reader.object(|reader, key| {
                match (key, reader.peek()?) {
                    (b"\"messages\"", b'[') => {
                        let mut messages = Vec::new();
                        let place = reader.list(|reader| {
                            messages.push(reader.message()?);
                            Some(())
                        })?;
                        read.messages = Some((place, messages));
                    }
                    (b"\"thread\"", b'{') => {
                        reader.object(|reader, key| {
                            let value = reader.skip()?;
                            read.continues_a_thread |= key == b"\"type\"" && value == b"\"continue\"";
                            Some(())
                        })?;
                    }
                    _ => drop(reader.skip()?),
                }
                Some(())
            })?;
        } else {
            reader.skip()?;
        }
        (reader.at == text.len()).then_some(read)
    }
}

/// A text that is what `JSON.stringify` writes, read once from front to back. `None` anywhere: it is not.
struct Reader<'a> {
    text: &'a [u8],
    at: usize,
    depth: usize,
}

/// As deep as `js::parse` goes: what it could read is written again by it and must be read here.
const MAX_DEPTH: usize = 127;

impl<'a> Reader<'a> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.at).copied()
    }

    fn take(&mut self, b: u8) -> Option<()> {
        self.at += 1;
        (self.text.get(self.at - 1) == Some(&b)).then_some(())
    }

    fn enter(&mut self, open: u8) -> Option<usize> {
        self.depth += 1;
        self.take(open).filter(|()| self.depth <= MAX_DEPTH).map(|()| self.at - 1)
    }

    /// Past a comma, which says that another follows, or past `close`.
    fn another(&mut self, close: u8) -> Option<bool> {
        let b = self.peek()?;
        self.at += 1;
        (b == b',' || b == close).then_some(b == b',')
    }

    fn object(&mut self, mut member: impl FnMut(&mut Self, &'a [u8]) -> Option<()>) -> Option<Range<usize>> {
        let from = self.enter(b'{')?;
        let mut keys = Keys::default();
        if self.peek()? == b'}' {
            self.at += 1;
        } else {
            loop {
                let key = self.string()?;
                keys.add(key)?;
                self.take(b':')?;
                member(self, key)?;
                if !self.another(b'}')? {
                    break;
                }
            }
        }
        self.depth -= 1;
        Some(from..self.at)
    }

    fn list(&mut self, mut item: impl FnMut(&mut Self) -> Option<()>) -> Option<Range<usize>> {
        let from = self.enter(b'[')?;
        if self.peek()? == b']' {
            self.at += 1;
        } else {
            loop {
                item(self)?;
                if !self.another(b']')? {
                    break;
                }
            }
        }
        self.depth -= 1;
        Some(from..self.at)
    }

    /// Past any value; returns its text.
    fn skip(&mut self) -> Option<&'a [u8]> {
        let from = self.at;
        match self.peek()? {
            b'{' => self.object(|reader, _| reader.skip().map(drop)).map(drop),
            b'[' => self.list(|reader| reader.skip().map(drop)).map(drop),
            b'"' => self.string().map(drop),
            _ => self.scalar(),
        }?;
        self.text.get(from..self.at)
    }

    /// A string, its quotes included.
    fn string(&mut self) -> Option<&'a [u8]> {
        let from = self.at;
        self.take(b'"')?;
        loop {
            let rest = self.text.get(self.at..)?;
            self.at += rest.iter().position(|&b| b == b'"' || b == b'\\' || b < b' ')?;
            match self.peek()? {
                b'"' => {
                    self.at += 1;
                    return self.text.get(from..self.at);
                }
                b'\\' => self.escape()?,
                _ => return None,
            }
        }
    }

    /// The escapes `JSON.stringify` has: the short ones, other control characters, and halves of surrogate pairs.
    fn escape(&mut self) -> Option<()> {
        let mut length = 2;
        match self.text.get(self.at + 1)? {
            b'"' | b'\\' | b'b' | b'f' | b'n' | b'r' | b't' => {}
            b'u' => {
                length = 6;
                match self.unit(self.at)? {
                    0x08 | 0x09 | 0x0a | 0x0c | 0x0d => return None,
                    0..=0x1f | 0xdc00..=0xdfff => {}
                    0xd800..=0xdbff if !matches!(self.unit(self.at + 6), Some(0xdc00..=0xdfff)) => {}
                    _ => return None,
                }
            }
            _ => return None,
        }
        self.at += length;
        Some(())
    }

    /// The code unit of a `\uXXXX` in lower case.
    fn unit(&self, at: usize) -> Option<u32> {
        let digits = self.text.get(at..at + 6)?.strip_prefix(b"\\u")?;
        digits.iter().try_fold(0, |unit, b| match b {
            b'0'..=b'9' => Some(unit * 16 + u32::from(b - b'0')),
            b'a'..=b'f' => Some(unit * 16 + u32::from(b - b'a') + 10),
            _ => None,
        })
    }

    /// `true`, `false`, `null` or a number.
    fn scalar(&mut self) -> Option<()> {
        let rest = self.text.get(self.at..)?;
        let end = rest.iter().position(|b| matches!(b, b',' | b']' | b'}')).unwrap_or(rest.len());
        let text = rest.get(..end)?;
        self.at += end;
        (matches!(text, b"true" | b"false" | b"null") || is_number(text)).then_some(())
    }

    fn message(&mut self) -> Option<Message<'a>> {
        let mut message = Message { place: 0..0, role: None, content: 0..0, blocks: Blocks::Other, edited: false };
        let from = self.at;
        if self.peek()? != b'{' {
            self.skip()?;
        } else {
            self.object(|reader, key| {
                match (key, reader.peek()?) {
                    (b"\"content\"", b'[') => {
                        let mut blocks = Vec::new();
                        message.content = reader.list(|reader| {
                            blocks.push(reader.block()?);
                            Some(())
                        })?;
                        message.blocks = Blocks::List(blocks);
                    }
                    (b"\"content\"", b'"') => {
                        let from = reader.at;
                        reader.string()?;
                        message.content = from..reader.at;
                        message.blocks = Blocks::Text;
                    }
                    (b"\"role\"", first) => {
                        let role = reader.skip()?;
                        let is_scalar = !matches!(first, b'{' | b'[');
                        let is_falsy = matches!(role, b"\"\"" | b"0" | b"null" | b"false");
                        message.role = (is_scalar && !is_falsy).then_some(role);
                    }
                    _ => drop(reader.skip()?),
                }
                Some(())
            })?;
        }
        message.place = from..self.at;
        Some(message)
    }

    fn block(&mut self) -> Option<Block<'a>> {
        let from = self.at;
        let (mut kind, mut id, mut answers) = (None, None, None);
        if self.peek()? != b'{' {
            self.skip()?;
        } else {
            self.object(|reader, key| {
                let value = reader.skip()?;
                match key {
                    b"\"type\"" => kind = Some(value),
                    b"\"id\"" => id = Some(value),
                    b"\"tool_use_id\"" => answers = Some(value),
                    _ => {}
                }
                Some(())
            })?;
        }
        let text_of = |value: Option<&'a [u8]>, of: &[u8]| value.filter(|v| kind == Some(of) && v.starts_with(b"\""));
        Some(Block {
            place: from..self.at,
            is_bare_text: false,
            call: text_of(id, b"\"tool_use\""),
            result: text_of(answers, b"\"tool_result\""),
        })
    }
}

/// Whether `JSON.stringify` writes this number so.
fn is_number(text: &[u8]) -> bool {
    let digits = text.strip_prefix(b"-").unwrap_or(text);
    if matches!(digits, [b'1'..=b'9', rest @ ..] if rest.len() < 15 && rest.iter().all(u8::is_ascii_digit)) {
        return true;
    }
    let value = std::str::from_utf8(text).ok().and_then(|text| text.parse::<f64>().ok()).filter(|x| x.is_finite());
    value.is_some_and(|value| js::to_string(value).as_bytes() == text)
}

/// The keys of an object so far. Of a repeated one the last value counts, and it stands at the first place; a key that
/// is an array index goes before the others, in numerical order. Neither can be in what `JSON.stringify` wrote.
#[derive(Default)]
struct Keys<'a> {
    few: Vec<&'a [u8]>,
    many: HashSet<&'a [u8]>,
    named: bool,
}

impl<'a> Keys<'a> {
    fn add(&mut self, key: &'a [u8]) -> Option<()> {
        const FEW: usize = 16;
        let index =
            |key: &[u8]| std::str::from_utf8(key).ok().and_then(|key| js::json::array_index(key.trim_matches('"')));
        match index(key) {
            // Until a name came, every key before it is an index too.
            Some(at) if self.named || self.few.last().and_then(|last| index(last)).is_some_and(|last| last >= at) => {
                return None;
            }
            Some(_) => {
                self.few.clear();
                self.few.push(key);
                return Some(());
            }
            None => {}
        }
        if !self.named {
            self.named = true;
            self.few.clear();
        }
        if self.few.contains(&key) || self.many.contains(&key) {
            return None;
        }
        self.few.push(key);
        if self.few.len() > FEW {
            self.many.extend(self.few.drain(..));
        }
        Some(())
    }
}

// ── Pruning ──────────────────────────────────────────────────

/// The ids of one kind in a message's blocks.
fn ids<'a>(message: Option<&Message<'a>>, id: fn(&Block<'a>) -> Option<&'a [u8]>) -> HashSet<&'a [u8]> {
    match message.map(|message| &message.blocks) {
        Some(Blocks::List(blocks)) => blocks.iter().filter_map(id).collect(),
        _ => HashSet::new(),
    }
}

/// The content as a list of blocks, taken out of the message; a string is one text block.
fn take_blocks<'a>(message: &mut Message<'a>) -> Vec<Block<'a>> {
    match std::mem::replace(&mut message.blocks, Blocks::Other) {
        Blocks::List(blocks) => blocks,
        Blocks::Text => {
            vec![Block { place: message.content.clone(), is_bare_text: true, call: None, result: None }]
        }
        Blocks::Other => Vec::new(),
    }
}

/// Removing whole messages can leave two of one role adjacent; roles have to alternate.
fn coalesce_same_role<'a>(messages: Vec<Message<'a>>) -> Vec<Message<'a>> {
    let mut out: Vec<Message<'a>> = Vec::with_capacity(messages.len());
    for mut message in messages {
        if let Some(prev) = out.last_mut()
            && prev.role.is_some()
            && prev.role == message.role
            && !matches!(prev.blocks, Blocks::Other)
            && !matches!(message.blocks, Blocks::Other)
        {
            let mut blocks = take_blocks(prev);
            blocks.append(&mut take_blocks(&mut message));
            prev.blocks = Blocks::List(blocks);
            prev.edited = true;
            continue;
        }
        out.push(message);
    }
    out
}

/// One pass: strip unpaired blocks, drop emptied messages, then merge neighbours. Returns whether it changed.
fn prune_once(messages: &mut Vec<Message<'_>>) -> bool {
    let mut changed = false;
    for i in 0..messages.len() {
        let answered_by_next = ids(messages.get(i + 1), |block| block.result);
        let grounded_by_prev = ids(i.checked_sub(1).and_then(|p| messages.get(p)), |block| block.call);
        let Some(message) = messages.get_mut(i) else { continue };
        let Blocks::List(blocks) = &mut message.blocks else { continue };
        let before = blocks.len();
        blocks.retain(|block| {
            let unanswered = block.call.is_some_and(|id| !answered_by_next.contains(id));
            let ungrounded = block.result.is_some_and(|id| !grounded_by_prev.contains(id));
            !(unanswered || ungrounded)
        });
        if blocks.len() != before {
            message.edited = true;
            changed = true;
        }
    }

    let before = messages.len();
    messages.retain(|message| !matches!(&message.blocks, Blocks::List(blocks) if blocks.is_empty()));
    if messages.len() != before {
        changed = true;
        *messages = coalesce_same_role(std::mem::take(messages));
    }
    changed
}

/// Prune to a fixed point: dropping a message shifts adjacency and can expose a new orphan.
fn prune_orphans(messages: &mut Vec<Message<'_>>) -> bool {
    let mut ever_changed = false;
    for _ in 0..1000 {
        if !prune_once(messages) {
            break;
        }
        ever_changed = true;
    }
    ever_changed
}

// ── Writing ──────────────────────────────────────────────────

/// The new body: ranges of the old one, joined where they are neighbours in it, and what is new between them.
struct Writer<'a> {
    text: &'a Bytes,
    parts: Vec<Bytes>,
    /// The range being extended; empty after something new.
    kept: Range<usize>,
}

impl Writer<'_> {
    fn flush(&mut self) {
        if !self.kept.is_empty() {
            self.parts.push(self.text.slice(self.kept.clone()));
        }
        self.kept = 0..0;
    }

    fn keep(&mut self, range: Range<usize>) {
        if !self.kept.is_empty() && self.kept.end == range.start {
            self.kept.end = range.end;
        } else {
            self.flush();
            self.kept = range;
        }
    }

    fn add(&mut self, text: &'static [u8]) {
        self.flush();
        self.parts.push(Bytes::from_static(text));
    }

    fn list<T: Placed>(&mut self, items: &[T], write: fn(&mut Self, &T)) {
        for (i, item) in items.iter().enumerate() {
            let comma = self.kept.end;
            if i > 0 && comma > 0 && comma + 1 == item.place().start && self.text.get(comma) == Some(&b',') {
                self.keep(comma..comma + 1);
            } else if i > 0 {
                self.add(b",");
            }
            write(self, item);
        }
    }

    fn message(&mut self, message: &Message<'_>) {
        let Blocks::List(blocks) = &message.blocks else { return self.keep(message.place.clone()) };
        if !message.edited {
            return self.keep(message.place.clone());
        }
        let content = message.content.clone();
        // A list keeps its brackets; a string that was joined with one gets new ones.
        let is_list = self.text.get(content.start) == Some(&b'[');
        self.keep(message.place.start..content.start + usize::from(is_list));
        if !is_list {
            self.add(b"[");
        }
        self.list(blocks, Self::block);
        if !is_list {
            self.add(b"]");
        }
        self.keep(content.end - usize::from(is_list)..message.place.end);
    }

    fn block(&mut self, block: &Block<'_>) {
        if block.is_bare_text {
            self.add(b"{\"type\":\"text\",\"text\":");
            self.keep(block.place.clone());
            self.add(b"}");
        } else {
            self.keep(block.place.clone());
        }
    }
}

trait Placed {
    fn place(&self) -> &Range<usize>;
}

impl Placed for Message<'_> {
    fn place(&self) -> &Range<usize> {
        &self.place
    }
}

impl Placed for Block<'_> {
    fn place(&self) -> &Range<usize> {
        &self.place
    }
}

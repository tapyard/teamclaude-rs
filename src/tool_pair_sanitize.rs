//! Drop orphaned `tool_use` / `tool_result` blocks, so a compacted or interrupted turn cannot wedge a session
//! with Anthropic's non-retryable 400 (`src/tool-pair-sanitize.js`).
//!
//! The rule is positional: every `tool_use` is answered in the immediately following message, and every
//! `tool_result` is grounded in the message right before. Only provably unpaired blocks are removed.
//!
//! Nearly every request has tool blocks and nearly none an orphan, so whether there is one is found out by reading along
//! (`Paired`), and the repair is made on the text (`text.rs`): the body as a tree is several times its size, for every
//! attempt of every request.

use std::collections::HashSet;

use bytes::Bytes;
use serde::de::{Deserialize, Deserializer, Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor};

use crate::cache_control_sanitize::{has_too_many_values, is_messages_request, request_json, reserialized};
use crate::model::includes;
use crate::transport::Parts;

mod text;

/// Strip orphaned blocks from a buffered `/v1/messages` body. The very same bytes come back when nothing was
/// unpaired, on a message-thread continue, and on anything unexpected.
pub fn sanitize_tool_pairs(body: Bytes, url: &str, content_type: Option<&str>) -> Parts {
    if body.is_empty()
        || !is_messages_request(url, content_type)
        || !(includes(&body, "\"tool_use\"") || includes(&body, "\"tool_result\""))
        || serde_json::from_slice::<Paired>(&body).is_ok()
        || has_too_many_values(&body)
    {
        return body.into();
    }
    let repaired = text::repaired(&body).or_else(|_| {
        // Written some other way, so the sample's output differs in more than the orphans: write it again first.
        request_json(&body).map_or(Ok(None), |payload| text::repaired(&reserialized(&payload)))
    });
    repaired.ok().flatten().unwrap_or_else(|| body.into())
}

// ── Looking without building ─────────────────────────────────

/// A visitor's answer to JSON of another shape than the one it reads: `$other`, whatever the value holds.
macro_rules! of_another_shape {
    ($other:expr; $($shape:ident)*) => { $(of_another_shape!(@ $shape $other);)* };
    (@ scalar $other:expr) => {
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok($other)
        }
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok($other)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok($other)
        }
        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok($other)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok($other)
        }
    };
    (@ text $other:expr) => {
        fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
            Ok($other)
        }
    };
    (@ list $other:expr) => {
        fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<Self::Value, A::Error> {
            while list.next_element::<IgnoredAny>()?.is_some() {}
            Ok($other)
        }
    };
    (@ object $other:expr) => {
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok($other)
        }
    };
}

macro_rules! reads {
    ($type:ty, $visitor:ident) => {
        impl<'de> Deserialize<'de> for $type {
            fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
                input.deserialize_any($visitor)
            }
        }
    };
}

/// A string, `None` for any other value.
struct Text(Option<String>);
struct TextVisitor;
reads!(Text, TextVisitor);

impl<'de> Visitor<'de> for TextVisitor {
    type Value = Text;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a value")
    }
    fn visit_str<E>(self, text: &str) -> Result<Text, E> {
        Ok(Text(Some(text.to_string())))
    }
    of_another_shape!(Text(None); scalar list object);
}

/// What pairing asks of a content block, or of `thread`: its type and its ids.
#[derive(Default)]
struct Block {
    kind: Option<String>,
    id: Option<String>,
    tool_use_id: Option<String>,
}
struct BlockVisitor;
reads!(Block, BlockVisitor);

impl<'de> Visitor<'de> for BlockVisitor {
    type Value = Block;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a value")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Block, A::Error> {
        let mut block = Block::default();
        // The last of a repeated key counts, as in `JSON.parse`.
        while let Some(key) = map.next_key::<Text>()? {
            let slot = match key.0.as_deref() {
                Some("type") => &mut block.kind,
                Some("id") => &mut block.id,
                Some("tool_use_id") => &mut block.tool_use_id,
                _ => {
                    map.next_value::<IgnoredAny>()?;
                    continue;
                }
            };
            *slot = map.next_value::<Text>()?.0;
        }
        Ok(block)
    }
    of_another_shape!(Block::default(); scalar text list);
}

/// The ids in a message's content, `None` when that is no list.
struct Content(Option<Ids>);
#[derive(Default)]
struct Ids {
    blocks: usize,
    calls: HashSet<String>,
    results: HashSet<String>,
}
struct ContentVisitor;
reads!(Content, ContentVisitor);

impl<'de> Visitor<'de> for ContentVisitor {
    type Value = Content;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a value")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<Content, A::Error> {
        let mut ids = Ids::default();
        while let Some(block) = list.next_element::<Block>()? {
            ids.blocks += 1;
            match block.kind.as_deref() {
                Some("tool_use") => ids.calls.extend(block.id),
                Some("tool_result") => ids.results.extend(block.tool_use_id),
                _ => {}
            }
        }
        Ok(Content(Some(ids)))
    }
    of_another_shape!(Content(None); scalar text object);
}

/// A message, by its content.
struct Message(Option<Ids>);
struct MessageVisitor;
reads!(Message, MessageVisitor);

impl<'de> Visitor<'de> for MessageVisitor {
    type Value = Message;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a value")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Message, A::Error> {
        let mut ids = None;
        while let Some(key) = map.next_key::<Text>()? {
            if key.0.as_deref() == Some("content") {
                ids = map.next_value::<Content>()?.0;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(Message(ids))
    }
    of_another_shape!(Message(None); scalar text list);
}

/// A list of messages in which `prune_once` would find nothing; reading any other fails.
struct PairedMessages;
struct PairedMessagesVisitor;
reads!(PairedMessages, PairedMessagesVisitor);

impl<'de> Visitor<'de> for PairedMessagesVisitor {
    type Value = PairedMessages;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a value")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<PairedMessages, A::Error> {
        let mut before = Ids::default();
        while let Some(Message(ids)) = list.next_element()? {
            let empty = ids.as_ref().is_some_and(|ids| ids.blocks == 0);
            let ids = ids.unwrap_or_default();
            // Every call answered and every result grounded.
            if empty || before.calls != ids.results {
                return Err(A::Error::custom("an orphan"));
            }
            before = ids;
        }
        if before.calls.is_empty() { Ok(PairedMessages) } else { Err(A::Error::custom("an unanswered call")) }
    }
    of_another_shape!(PairedMessages; scalar text object);
}

/// A body in which there is nothing to repair. Reading fails on any other, and on whatever this reader and `JSON.parse`
/// may see differently: then the body is looked at whole.
struct Paired;
struct PairedVisitor;
reads!(Paired, PairedVisitor);

impl<'de> Visitor<'de> for PairedVisitor {
    type Value = Paired;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Paired, A::Error> {
        while let Some(key) = map.next_key::<Text>()? {
            if key.0.as_deref() == Some("messages") {
                map.next_value::<PairedMessages>()?;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(Paired)
    }
}

#[cfg(test)]
mod tests;

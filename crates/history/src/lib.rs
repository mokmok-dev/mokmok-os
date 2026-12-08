//! Which prompt prefixes may be reused for a fork.
//!
//! A history is a prompt that grows: a head fixed when the history is created, then bytes
//! appended after it. The head is a [`Prefix`]: the model, the tool schemas, the system
//! prompt and the shared history bytes, in that order. A fork does not copy a history; it
//! writes a new stream that names its parent and the parent version it shares.
//!
//! # The hash is an index, not the proof
//!
//! [`Prefix::hash`] returns a 128-bit [`Hash`] over the canonical bytes of the four
//! fields. It is the token a cache is keyed by, and the only thing it may do here is find a
//! candidate. [`decide`] compares the candidate's bytes with the bytes recorded for the
//! parent before it allows a fork, so two prefixes that happen to hash alike are still two
//! different prefixes and [`Refusal::PrefixMismatch`] is the refusal. Correctness never
//! rests on the hash being collision free.
//!
//! # Streams
//!
//! One stream per history, `history/<id>`, holding three kinds of event:
//!
//! - `prefix`: the canonical bytes of the head and its [`Hash`]. Written once, at version 1
//!   of a created history and at version 2 of a forked one.
//! - `forked`: the child, the parent and the parent version that was shared. Written as
//!   version 1 of the child.
//! - `appended`: new history bytes after the head, with the length they lead to.
//!
//! A fork writes `forked` and then `prefix` in one append, so the child records its own
//! head without copying the parent's stream and without changing a byte of it. Nothing
//! here updates or deletes anything in a parent stream.
//!
//! ```
//! use history::{History, Prefix};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut history = History::open_in_memory()?;
//! let head = Prefix::new(b"model-1", b"tools", b"system", b"shared");
//! history.create("command-1", "main", head.clone())?;
//! history.append("command-2", "main", b" and more")?;
//! assert_eq!(history.head("main")?.length, 15);
//!
//! // A fork reuses the head only because the bytes match exactly.
//! let branch = history.fork("command-3", "branch", "main", 2, head)?;
//! assert_eq!(branch.fork.as_ref().map(|point| point.at), Some(2));
//! assert_eq!(branch.length, 15);
//! assert_eq!(history.head("main")?.versions, 2);
//! # Ok(())
//! # }
//! ```

use std::fmt;
use std::path::Path;

use eventstore::{NewEvent, Store, StoredEvent};

/// Prefix of the stream that holds one history, followed by its identifier.
const STREAM_PREFIX: &str = "history/";

/// Width of a length prefix in the canonical encoding of a [`Prefix`], in bytes.
const LENGTH_BYTES: usize = 8;

/// Width of one hash lane, in bytes.
const LANE_BYTES: usize = 8;

/// Width of a [`Hash`] in bytes: two lanes.
const HASH_BYTES: usize = 16;

/// `FNV-1a` 64-bit prime.
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Offset of the first hash lane.
const LANE_ONE: u64 = 0xcbf2_9ce4_8422_2325;

/// Offset of the second hash lane, which is not the first.
const LANE_TWO: u64 = 0x9ce4_8422_cbf2_2325;

/// A 128-bit content token over a [`Prefix`].
///
/// The token is index material for a cache, never proof of equality: [`decide`] compares
/// bytes before it reuses a prefix, so a collision costs a refusal and nothing else.
pub type Hash = [u8; HASH_BYTES];

/// The four things a prompt prefix is made of, in the order they are hashed.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Prefix {
    /// Identifier of the model the prompt is for.
    pub model: Vec<u8>,
    /// The tool schemas the prompt carries.
    pub tools: Vec<u8>,
    /// The system prompt.
    pub system: Vec<u8>,
    /// The history bytes shared by everything that may reuse the prefix.
    pub history: Vec<u8>,
}

impl Prefix {
    /// A prefix from its four parts.
    #[must_use]
    pub fn new(
        model: impl Into<Vec<u8>>,
        tools: impl Into<Vec<u8>>,
        system: impl Into<Vec<u8>>,
        history: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            model: model.into(),
            tools: tools.into(),
            system: system.into(),
            history: history.into(),
        }
    }

    /// The canonical bytes: every field length-prefixed, in a fixed order.
    ///
    /// The length prefix is what keeps `("ab", "c")` and `("a", "bc")` apart, both in these
    /// bytes and in the [`Hash`] taken over them.
    #[must_use]
    pub fn bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        for field in [&self.model, &self.tools, &self.system, &self.history] {
            bytes.extend_from_slice(&size(field.len()).to_le_bytes());
            bytes.extend_from_slice(field);
        }
        bytes
    }

    /// The token over [`bytes`](Prefix::bytes).
    ///
    /// Two lanes of `FNV-1a`, with distinct offsets, so the token is 128 bits wide.
    #[must_use]
    pub fn hash(&self) -> Hash {
        hash_bytes(&self.bytes())
    }

    /// A prefix read back from its canonical [`bytes`](Prefix::bytes).
    fn parse(bytes: &[u8]) -> Option<Self> {
        let mut at = 0;
        let model = field(bytes, &mut at)?;
        let tools = field(bytes, &mut at)?;
        let system = field(bytes, &mut at)?;
        let history = field(bytes, &mut at)?;
        if at == bytes.len() {
            Some(Self {
                model,
                tools,
                system,
                history,
            })
        } else {
            None
        }
    }
}

/// One lane of `FNV-1a` over `bytes`, starting from `offset`.
fn lane(bytes: &[u8], offset: u64) -> u64 {
    let mut hash = offset;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// The two-lane token over `bytes`.
fn hash_bytes(bytes: &[u8]) -> Hash {
    let mut token = [0_u8; HASH_BYTES];
    token[..LANE_BYTES].copy_from_slice(&lane(bytes, LANE_ONE).to_le_bytes());
    token[LANE_BYTES..].copy_from_slice(&lane(bytes, LANE_TWO).to_le_bytes());
    token
}

/// One length-prefixed field of the canonical encoding, read from `at`.
fn field(bytes: &[u8], at: &mut usize) -> Option<Vec<u8>> {
    let start = at.checked_add(LENGTH_BYTES)?;
    let mut header = [0_u8; LENGTH_BYTES];
    header.copy_from_slice(bytes.get(*at..start)?);
    let length = usize::try_from(u64::from_le_bytes(header)).ok()?;
    let end = start.checked_add(length)?;
    let field = bytes.get(start..end)?.to_vec();
    *at = end;
    Some(field)
}

/// A byte count as the `u64` the events record, saturating where the count cannot fit.
fn size(length: usize) -> u64 {
    u64::try_from(length).unwrap_or(u64::MAX)
}

/// The recorded head of a history.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Head {
    /// The recorded prefix: the bytes a fork must match exactly.
    pub prefix: Prefix,
    /// The token the prefix was recorded with. An index, never proof.
    pub hash: Hash,
    /// The parent and version this history was forked from, when it was forked.
    pub fork: Option<ForkPoint>,
    /// Length of the history in bytes: its head and everything appended after it.
    pub length: u64,
    /// How many events the history's stream holds.
    pub versions: u64,
}

/// Where a history was forked from.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ForkPoint {
    /// The history this one shares.
    pub parent: String,
    /// The parent version that was shared.
    pub at: u64,
}

/// A parent history as a fork needs it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Parent {
    /// The parent's head, for its bytes and its version count.
    pub head: Head,
    /// The parent's length at each of its versions, oldest first, so a fork at version `n`
    /// shares `lengths[n - 1]`.
    pub lengths: Vec<u64>,
}

/// What the streams already say about a command's target and parent.
///
/// Both are read before [`decide`] runs; `None` means the stream holds no events.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Recorded {
    /// The history the command writes to, folded to its head.
    pub target: Option<Head>,
    /// The parent a fork names.
    pub parent: Option<Parent>,
}

/// Something a caller asks for.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    /// Record a prefix as version 1 of a new history.
    Create {
        /// The head the history starts with.
        prefix: Prefix,
    },
    /// Start a history that shares a version of another one.
    Fork {
        /// The history being created. The events are written to its stream.
        child: String,
        /// The history being shared.
        parent: String,
        /// The parent version being shared.
        at: u64,
        /// The head for the child. It must match the parent's head byte for byte.
        prefix: Prefix,
    },
    /// Grow a history by bytes after its shared head.
    Append {
        /// The bytes to append.
        bytes: Vec<u8>,
    },
}

/// One event of a history stream.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Event {
    /// The head, written once per history.
    Prefix {
        /// The canonical head.
        prefix: Prefix,
        /// Its token.
        hash: Hash,
    },
    /// The parent a history shares, written as version 1 of the child.
    Forked {
        /// The history being created.
        child: String,
        /// The history being shared.
        parent: String,
        /// The parent version being shared.
        at: u64,
        /// The child's length after the fork: the parent's length at `at`.
        length: u64,
    },
    /// History bytes after the head.
    Appended {
        /// The bytes added after the head.
        bytes: Vec<u8>,
        /// The history length they lead to.
        length: u64,
    },
}

/// What [`decide`] makes of a command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Decision {
    /// Run the command: append these events, reaching this head.
    Accept {
        /// The head the history reaches once the events are written.
        head: Head,
        /// The events to append, in order, after the target's head.
        events: Vec<Event>,
    },
    /// Refuse the command. Nothing is written.
    Refuse(Refusal),
}

/// Why a command is refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// The history already exists: a history is created or forked once.
    AlreadyUsed,
    /// The fork names a parent with no events.
    UnknownParent,
    /// The fork names a version the parent does not have.
    MissingVersion,
    /// The fork's head has a different token than the parent's recorded head.
    HashMismatch,
    /// The fork's head has different bytes than the parent's recorded head.
    PrefixMismatch,
    /// There is no head to append after.
    NoPrefix,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyUsed => f.write_str("the history already has events"),
            Self::UnknownParent => f.write_str("the parent history has no events"),
            Self::MissingVersion => f.write_str("the parent history lacks that version"),
            Self::HashMismatch => f.write_str("the head token differs from the parent's"),
            Self::PrefixMismatch => f.write_str("the head bytes differ from the parent's"),
            Self::NoPrefix => f.write_str("the history has no head to append after"),
        }
    }
}

/// Decide one command against what the streams already record.
///
/// The two reasons a fork can be refused are not one reason: a different token is refused
/// before any comparison of bytes, and equal tokens over different bytes are refused by
/// [`Refusal::PrefixMismatch`]. Bytes are the proof.
#[must_use]
pub fn decide(recorded: &Recorded, command: Command) -> Decision {
    match command {
        Command::Create { prefix } => {
            if recorded.target.is_some() {
                return Decision::Refuse(Refusal::AlreadyUsed);
            }
            let hash = prefix.hash();
            Decision::Accept {
                head: Head {
                    length: size(prefix.history.len()),
                    prefix: prefix.clone(),
                    hash,
                    fork: None,
                    versions: 1,
                },
                events: vec![Event::Prefix { prefix, hash }],
            }
        }
        Command::Fork {
            child,
            parent,
            at,
            prefix,
        } => {
            if recorded.target.is_some() {
                return Decision::Refuse(Refusal::AlreadyUsed);
            }
            let Some(source) = &recorded.parent else {
                return Decision::Refuse(Refusal::UnknownParent);
            };
            let shared = usize::try_from(at)
                .ok()
                .and_then(|version| version.checked_sub(1))
                .and_then(|index| source.lengths.get(index));
            let Some(shared) = shared else {
                return Decision::Refuse(Refusal::MissingVersion);
            };
            let shared = *shared;
            let hash = prefix.hash();
            if source.head.hash != hash {
                return Decision::Refuse(Refusal::HashMismatch);
            }
            if source.head.prefix != prefix {
                return Decision::Refuse(Refusal::PrefixMismatch);
            }
            Decision::Accept {
                head: Head {
                    length: shared,
                    prefix: prefix.clone(),
                    hash,
                    fork: Some(ForkPoint {
                        parent: parent.clone(),
                        at,
                    }),
                    versions: 2,
                },
                events: vec![
                    Event::Forked {
                        child,
                        parent,
                        at,
                        length: shared,
                    },
                    Event::Prefix { prefix, hash },
                ],
            }
        }
        Command::Append { bytes } => {
            let Some(head) = &recorded.target else {
                return Decision::Refuse(Refusal::NoPrefix);
            };
            let length = head.length + size(bytes.len());
            Decision::Accept {
                head: Head {
                    length,
                    versions: head.versions + 1,
                    ..head.clone()
                },
                events: vec![Event::Appended { bytes, length }],
            }
        }
    }
}

/// The kind of an event as it is stored.
const fn kind(event: &Event) -> &'static str {
    match event {
        Event::Prefix { .. } => "prefix",
        Event::Forked { .. } => "forked",
        Event::Appended { .. } => "appended",
    }
}

/// The payload of an event: hex, so no byte needs escaping.
fn payload(event: &Event) -> String {
    match event {
        Event::Prefix { prefix, hash } => format!("{} {}", hex(&prefix.bytes()), hex(hash)),
        Event::Forked {
            child,
            parent,
            at,
            length,
        } => format!(
            "{} {} {at} {length}",
            hex(child.as_bytes()),
            hex(parent.as_bytes())
        ),
        Event::Appended { bytes, length } => format!("{} {length}", hex(bytes)),
    }
}

/// The store row for one event.
fn encode(event: &Event) -> NewEvent {
    NewEvent {
        kind: kind(event).to_owned(),
        payload: payload(event),
    }
}

/// The event a stored row holds.
fn decode(stored: &StoredEvent) -> Result<Event, Error> {
    let payload = stored.payload.as_str();
    match stored.kind.as_str() {
        "prefix" => {
            let (head, token) = payload.split_once(' ').ok_or(Error::Corrupt)?;
            let bytes = unhex(head).ok_or(Error::Corrupt)?;
            let prefix = Prefix::parse(&bytes).ok_or(Error::Corrupt)?;
            let hash = unhex(token).ok_or(Error::Corrupt)?;
            Ok(Event::Prefix {
                prefix,
                hash: hash.try_into().map_err(|_| Error::Corrupt)?,
            })
        }
        "forked" => {
            let fields: Vec<&str> = payload.split(' ').collect();
            let [child, parent, at, length] = fields.as_slice() else {
                return Err(Error::Corrupt);
            };
            Ok(Event::Forked {
                child: text(child)?,
                parent: text(parent)?,
                at: number(at)?,
                length: number(length)?,
            })
        }
        "appended" => {
            let (bytes, length) = payload.split_once(' ').ok_or(Error::Corrupt)?;
            Ok(Event::Appended {
                bytes: unhex(bytes).ok_or(Error::Corrupt)?,
                length: number(length)?,
            })
        }
        _ => Err(Error::Corrupt),
    }
}

/// Lowercase hex of `bytes`.
fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        text.push(char::from(DIGITS[usize::from(byte >> 4)]));
        text.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    text
}

/// The bytes lowercase hex `text` stands for.
fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let mut bytes = Vec::with_capacity(text.len() / 2);
    for pair in text.as_bytes().chunks(2) {
        let high = digit(pair[0])?;
        let low = digit(pair[1])?;
        bytes.push((high << 4) + low);
    }
    Some(bytes)
}

/// The value of one hex digit.
const fn digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// A hex field read back as text.
fn text(hex: &str) -> Result<String, Error> {
    let bytes = unhex(hex).ok_or(Error::Corrupt)?;
    String::from_utf8(bytes).map_err(|_| Error::Corrupt)
}

/// A decimal field read back as a number.
fn number(text: &str) -> Result<u64, Error> {
    text.parse().map_err(|_| Error::Corrupt)
}

/// One stream while its events are being read.
struct Drawn {
    /// The head, once a `prefix` event has been read.
    prefix: Option<(Prefix, Hash)>,
    /// The parent a `forked` event named.
    fork: Option<ForkPoint>,
    /// The length the last event recorded.
    length: u64,
    /// How many events have been read.
    versions: u64,
}

impl Drawn {
    /// A stream whose first event is a `prefix`.
    fn created(prefix: Prefix, hash: Hash) -> Self {
        Self {
            length: size(prefix.history.len()),
            prefix: Some((prefix, hash)),
            fork: None,
            versions: 1,
        }
    }

    /// A stream whose first event is a `forked`.
    const fn forked(fork: ForkPoint, length: u64) -> Self {
        Self {
            length,
            prefix: None,
            fork: Some(fork),
            versions: 1,
        }
    }

    /// The head event of a forked stream, which only fits before the stream has a head.
    fn prefixed(self, prefix: Prefix, hash: Hash) -> Result<Self, Error> {
        if self.prefix.is_some() {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            length: self.length,
            prefix: Some((prefix, hash)),
            fork: self.fork,
            versions: self.versions + 1,
        })
    }

    /// History bytes after the head, which must lead to exactly `length`.
    fn appended(self, bytes: &[u8], length: u64) -> Result<Self, Error> {
        if self.prefix.is_none() || self.length + size(bytes.len()) != length {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            length,
            prefix: self.prefix,
            fork: self.fork,
            versions: self.versions + 1,
        })
    }

    /// The head this stream ends at.
    fn finish(self) -> Result<Head, Error> {
        let Some((prefix, hash)) = self.prefix else {
            return Err(Error::Corrupt);
        };
        Ok(Head {
            prefix,
            hash,
            fork: self.fork,
            length: self.length,
            versions: self.versions,
        })
    }
}

/// What one stream holds: the head it ends at and the length at each of its versions.
struct Fold {
    /// The head, `None` when the stream is empty.
    head: Option<Head>,
    /// The history length after each event, oldest first.
    lengths: Vec<u64>,
}

/// Read the head and every version's length out of one stream.
fn fold(events: &[StoredEvent]) -> Result<Fold, Error> {
    let mut state: Option<Drawn> = None;
    let mut lengths = Vec::with_capacity(events.len());
    for stored in events {
        let drawn = draw(state.take(), decode(stored)?)?;
        lengths.push(drawn.length);
        state = Some(drawn);
    }
    Ok(Fold {
        head: state.map(Drawn::finish).transpose()?,
        lengths,
    })
}

/// Apply one event to the stream it belongs to.
fn draw(state: Option<Drawn>, event: Event) -> Result<Drawn, Error> {
    match (state, event) {
        (None, Event::Prefix { prefix, hash }) => Ok(Drawn::created(prefix, hash)),
        (Some(drawn), Event::Prefix { prefix, hash }) => drawn.prefixed(prefix, hash),
        (
            None,
            Event::Forked {
                parent, at, length, ..
            },
        ) => Ok(Drawn::forked(ForkPoint { parent, at }, length)),
        (Some(_), Event::Forked { .. }) | (None, Event::Appended { .. }) => Err(Error::Corrupt),
        (Some(drawn), Event::Appended { bytes, length }) => drawn.appended(&bytes, length),
    }
}

/// The name of the stream that holds one history.
fn stream_name(id: &str) -> String {
    format!("{STREAM_PREFIX}{id}")
}

/// The history layer over one event store.
pub struct History {
    store: Store,
}

impl History {
    /// Open an in-memory store.
    ///
    /// # Errors
    ///
    /// Fails when the store cannot be created.
    pub fn open_in_memory() -> Result<Self, Error> {
        Ok(Self {
            store: Store::open_in_memory()?,
        })
    }

    /// Open a store at `path`.
    ///
    /// # Errors
    ///
    /// Fails when the database cannot be opened or prepared.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Ok(Self {
            store: Store::open(path)?,
        })
    }

    /// Create the history `id` with `prefix` as its head.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Refused`] when `id` already has events, and with
    /// [`Error::Store`] when the write cannot be made.
    pub fn create(&mut self, command_id: &str, id: &str, prefix: Prefix) -> Result<Head, Error> {
        self.run(command_id, id, Command::Create { prefix })
    }

    /// Create the history `child` from version `at` of `parent`.
    ///
    /// `prefix` must be the parent's head byte for byte, or the fork is refused.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Refused`] when the fork is not allowed, and with
    /// [`Error::Store`] when the write cannot be made.
    pub fn fork(
        &mut self,
        command_id: &str,
        child: &str,
        parent: &str,
        at: u64,
        prefix: Prefix,
    ) -> Result<Head, Error> {
        self.run(
            command_id,
            child,
            Command::Fork {
                child: child.to_owned(),
                parent: parent.to_owned(),
                at,
                prefix,
            },
        )
    }

    /// Append `bytes` after the head of the history `id`.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Refused`] when `id` has no head, and with [`Error::Store`] when
    /// the write cannot be made.
    pub fn append(&mut self, command_id: &str, id: &str, bytes: &[u8]) -> Result<Head, Error> {
        self.run(
            command_id,
            id,
            Command::Append {
                bytes: bytes.to_vec(),
            },
        )
    }

    /// The head of the history `id`.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Missing`] when `id` has no events, and with [`Error::Corrupt`]
    /// when its stream cannot be read back as a history.
    pub fn head(&self, id: &str) -> Result<Head, Error> {
        let events = self.store.load(&stream_name(id))?;
        fold(&events)?.head.ok_or(Error::Missing)
    }

    /// The recorded prefix of the history `id`.
    ///
    /// # Errors
    ///
    /// Fails as [`head`](History::head) does.
    pub fn prefix(&self, id: &str) -> Result<Prefix, Error> {
        Ok(self.head(id)?.prefix)
    }

    /// Decide and write one command, once, returning the head it reaches.
    fn run(&mut self, command_id: &str, id: &str, command: Command) -> Result<Head, Error> {
        let stream = stream_name(id);
        let events = self.store.load(&stream)?;
        let expected = events.last().map_or(0, |event| event.version);
        let target = fold(&events)?.head;

        // A replayed command id is idempotent: nothing is written, and the history must
        // already be there for there to be a head to return.
        if self.store.receipt(command_id)?.is_some() {
            self.store.append(command_id, &stream, expected, &[])?;
            return target.ok_or(Error::Missing);
        }

        let recorded = Recorded {
            target,
            parent: self.parent(&command)?,
        };
        let (head, written) = match decide(&recorded, command) {
            Decision::Accept { head, events } => (head, events),
            Decision::Refuse(reason) => return Err(Error::Refused(reason)),
        };
        let new_events: Vec<NewEvent> = written.iter().map(encode).collect();
        self.store
            .append(command_id, &stream, expected, &new_events)?;
        Ok(head)
    }

    /// The parent a fork names, read from the parent's own stream.
    fn parent(&self, command: &Command) -> Result<Option<Parent>, Error> {
        let Command::Fork { parent, .. } = command else {
            return Ok(None);
        };
        let fold = fold(&self.store.load(&stream_name(parent))?)?;
        let Fold { head, lengths } = fold;
        Ok(head.map(|head| Parent { head, lengths }))
    }
}

/// Everything this layer can fail with.
#[derive(Debug)]
pub enum Error {
    /// The store refused the operation.
    Store(eventstore::Error),
    /// The command is refused, and nothing was written.
    Refused(Refusal),
    /// The history has no events.
    Missing,
    /// The stored events do not read back as a history.
    Corrupt,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => write!(f, "the event store failed: {error}"),
            Self::Refused(reason) => write!(f, "the command is refused: {reason}"),
            Self::Missing => f.write_str("the history has no events"),
            Self::Corrupt => f.write_str("the history stream cannot be read back"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Refused(_) | Self::Missing | Self::Corrupt => None,
        }
    }
}

impl From<eventstore::Error> for Error {
    fn from(error: eventstore::Error) -> Self {
        Self::Store(error)
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as StdError;

    use super::*;

    type TestResult = Result<(), Box<dyn StdError>>;

    /// A head with a few bytes in every field.
    fn prefix() -> Prefix {
        Prefix::new(b"model", b"tools", b"system", b"shared")
    }

    /// A head that differs from [`prefix`] in one field only.
    fn other() -> Prefix {
        Prefix::new(b"model", b"tools", b"other", b"shared")
    }

    /// The head a created history would have, built without asking [`decide`].
    fn created(head: Prefix) -> Head {
        Head {
            hash: head.hash(),
            fork: None,
            length: size(head.history.len()),
            prefix: head,
            versions: 1,
        }
    }

    /// What a fork sees when its parent is `head` with those version lengths.
    fn parent(head: Head, lengths: Vec<u64>) -> Recorded {
        Recorded {
            target: None,
            parent: Some(Parent { head, lengths }),
        }
    }

    /// The head and events of an accepted decision.
    fn accepted(decision: Decision) -> Result<(Head, Vec<Event>), String> {
        match decision {
            Decision::Accept { head, events } => Ok((head, events)),
            Decision::Refuse(reason) => Err(format!("the command was refused: {reason}")),
        }
    }

    /// The store rows for a run of events.
    fn rows_for(events: impl IntoIterator<Item = Event>) -> Vec<StoredEvent> {
        events
            .into_iter()
            .enumerate()
            .map(|(index, event)| {
                let row = encode(&event);
                StoredEvent {
                    version: u64::try_from(index).unwrap_or(u64::MAX) + 1,
                    kind: row.kind,
                    payload: row.payload,
                }
            })
            .collect()
    }

    #[test]
    fn create_records_the_head_at_version_one() -> TestResult {
        let head = prefix();
        let (reached, events) = accepted(decide(
            &Recorded::default(),
            Command::Create {
                prefix: head.clone(),
            },
        ))?;
        assert_eq!(reached, created(head.clone()));
        assert_eq!(reached.length, 6);
        assert_eq!(
            events,
            vec![Event::Prefix {
                prefix: head.clone(),
                hash: head.hash(),
            }]
        );
        Ok(())
    }

    #[test]
    fn create_on_a_used_history_is_refused() {
        let decision = decide(
            &Recorded {
                target: Some(created(prefix())),
                parent: None,
            },
            Command::Create { prefix: prefix() },
        );
        assert_eq!(decision, Decision::Refuse(Refusal::AlreadyUsed));
    }

    #[test]
    fn fork_records_the_parent_and_the_shared_length() -> TestResult {
        let recorded = parent(created(prefix()), vec![6, 7, 9]);
        let (reached, events) = accepted(decide(
            &recorded,
            Command::Fork {
                child: "child".to_owned(),
                parent: "parent".to_owned(),
                at: 2,
                prefix: prefix(),
            },
        ))?;
        assert_eq!(reached.length, 7, "the length at version 2, not the head's");
        assert_eq!(reached.versions, 2);
        assert_eq!(reached.prefix, prefix());
        assert_eq!(
            reached.fork,
            Some(ForkPoint {
                parent: "parent".to_owned(),
                at: 2,
            })
        );
        assert_eq!(
            events,
            vec![
                Event::Forked {
                    child: "child".to_owned(),
                    parent: "parent".to_owned(),
                    at: 2,
                    length: 7,
                },
                Event::Prefix {
                    prefix: prefix(),
                    hash: prefix().hash(),
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn a_fork_of_the_head_shares_the_head_length() -> TestResult {
        let recorded = parent(created(prefix()), vec![6, 7]);
        let (reached, events) = accepted(decide(
            &recorded,
            Command::Fork {
                child: "child".to_owned(),
                parent: "parent".to_owned(),
                at: 2,
                prefix: prefix(),
            },
        ))?;
        assert_eq!(reached.length, 7);
        assert!(matches!(events[0], Event::Forked { length: 7, .. }));
        Ok(())
    }

    #[test]
    fn fork_of_a_missing_version_is_refused() {
        let recorded = parent(created(prefix()), vec![6, 7]);
        for at in [0, 3, 9] {
            let decision = decide(
                &recorded,
                Command::Fork {
                    child: "child".to_owned(),
                    parent: "parent".to_owned(),
                    at,
                    prefix: prefix(),
                },
            );
            assert_eq!(
                decision,
                Decision::Refuse(Refusal::MissingVersion),
                "at {at}"
            );
        }
    }

    #[test]
    fn fork_of_an_unknown_parent_is_refused() {
        let decision = decide(
            &Recorded::default(),
            Command::Fork {
                child: "child".to_owned(),
                parent: "parent".to_owned(),
                at: 1,
                prefix: prefix(),
            },
        );
        assert_eq!(decision, Decision::Refuse(Refusal::UnknownParent));
    }

    #[test]
    fn fork_on_a_used_history_is_refused() {
        let decision = decide(
            &Recorded {
                target: Some(created(prefix())),
                parent: Some(Parent {
                    head: created(prefix()),
                    lengths: vec![6],
                }),
            },
            Command::Fork {
                child: "child".to_owned(),
                parent: "parent".to_owned(),
                at: 1,
                prefix: prefix(),
            },
        );
        assert_eq!(decision, Decision::Refuse(Refusal::AlreadyUsed));
    }

    #[test]
    fn fork_with_a_different_token_is_refused() {
        let decision = decide(
            &parent(created(prefix()), vec![6]),
            Command::Fork {
                child: "child".to_owned(),
                parent: "parent".to_owned(),
                at: 1,
                prefix: other(),
            },
        );
        assert_eq!(decision, Decision::Refuse(Refusal::HashMismatch));
    }

    #[test]
    fn fork_with_equal_tokens_and_different_bytes_is_refused() {
        let candidate = other();
        // A collision, injected where the pure core takes its input: the recorded head has
        // one prefix's bytes but the other prefix's token. The bytes must still decide.
        let collided = Head {
            hash: candidate.hash(),
            ..created(prefix())
        };
        assert_ne!(collided.prefix, candidate);
        assert_eq!(collided.hash, candidate.hash());
        let decision = decide(
            &parent(collided, vec![6]),
            Command::Fork {
                child: "child".to_owned(),
                parent: "parent".to_owned(),
                at: 1,
                prefix: candidate,
            },
        );
        assert_eq!(decision, Decision::Refuse(Refusal::PrefixMismatch));
    }

    #[test]
    fn append_grows_the_head_and_the_version() -> TestResult {
        let (reached, events) = accepted(decide(
            &Recorded {
                target: Some(created(prefix())),
                parent: None,
            },
            Command::Append {
                bytes: b"+more".to_vec(),
            },
        ))?;
        assert_eq!(reached.length, 11);
        assert_eq!(reached.versions, 2);
        assert_eq!(reached.prefix, prefix());
        assert_eq!(
            events,
            vec![Event::Appended {
                bytes: b"+more".to_vec(),
                length: 11,
            }]
        );
        Ok(())
    }

    #[test]
    fn append_of_nothing_grows_only_the_version() -> TestResult {
        let head = created(prefix());
        let (reached, events) = accepted(decide(
            &Recorded {
                target: Some(head.clone()),
                parent: None,
            },
            Command::Append { bytes: Vec::new() },
        ))?;
        assert_eq!(reached.length, head.length);
        assert_eq!(reached.versions, head.versions + 1);
        assert!(matches!(events[0], Event::Appended { length, .. } if length == head.length));
        Ok(())
    }

    #[test]
    fn append_without_a_head_is_refused() {
        let decision = decide(
            &Recorded::default(),
            Command::Append {
                bytes: b"x".to_vec(),
            },
        );
        assert_eq!(decision, Decision::Refuse(Refusal::NoPrefix));
    }

    #[test]
    fn the_canonical_bytes_are_length_prefixed() {
        let left = Prefix::new(b"ab", b"c", b"", b"");
        let right = Prefix::new(b"a", b"bc", b"", b"");
        assert_ne!(left.bytes(), right.bytes());
        assert_ne!(left.hash(), right.hash());

        let mut wanted = Vec::new();
        for field in [b"ab".as_slice(), b"c", b"", b""] {
            wanted.extend_from_slice(&size(field.len()).to_le_bytes());
            wanted.extend_from_slice(field);
        }
        assert_eq!(left.bytes(), wanted);
    }

    #[test]
    fn the_canonical_bytes_round_trip() {
        let heads = [
            Prefix::new(b"", b"", b"", b""),
            prefix(),
            Prefix::new(b"model", b"", b"system", b""),
            Prefix::new(vec![0xff; 300], b"tab\t", b"new\nline", b"space "),
        ];
        for head in heads {
            assert_eq!(Prefix::parse(&head.bytes()), Some(head.clone()), "{head:?}");
        }
    }

    #[test]
    fn a_field_that_runs_past_the_bytes_is_not_a_head() {
        let bytes = prefix().bytes();
        for length in 0..bytes.len() {
            assert_eq!(Prefix::parse(&bytes[..length]), None, "cut at {length}");
        }
        let mut trailing = bytes;
        trailing.push(0);
        assert_eq!(Prefix::parse(&trailing), None);
        assert_eq!(Prefix::parse(&[]), None);
        // A length header that claims more bytes than the encoding holds.
        assert_eq!(Prefix::parse(&u64::MAX.to_le_bytes()), None);
        // A length that does not fit a `usize`, or runs past the bytes.
        assert_eq!(
            Prefix::parse(&[0xff; LENGTH_BYTES]),
            None,
            "a length wider than the encoding"
        );
    }

    #[test]
    fn the_hash_is_pinned_by_its_bytes() {
        assert_eq!(
            hex(&prefix().hash()),
            "7f2ee04d0302743b7f2e30a7cfde8052",
            "the pinned token of the sample head"
        );
    }

    #[test]
    fn the_hash_moves_with_every_field() {
        let base = prefix().hash();
        let moved = [
            Prefix::new(b"model!", b"tools", b"system", b"shared").hash(),
            Prefix::new(b"model", b"tools!", b"system", b"shared").hash(),
            Prefix::new(b"model", b"tools", b"system!", b"shared").hash(),
            Prefix::new(b"model", b"tools", b"system", b"shared!").hash(),
        ];
        for hash in moved {
            assert_ne!(hash, base);
        }
        assert_eq!(prefix().hash(), base, "the token is deterministic");
    }

    #[test]
    fn two_lanes_make_a_wide_token() {
        let token = prefix().hash();
        let (low, high) = token.split_at(LANE_BYTES);
        assert_ne!(low, high, "one lane cannot fill both halves");
        assert_eq!(token.len(), HASH_BYTES);
        assert_ne!(
            lane(&prefix().bytes(), LANE_ONE),
            lane(&prefix().bytes(), LANE_TWO)
        );
    }

    #[test]
    fn every_byte_value_survives_hex() {
        let bytes: Vec<u8> = (0..=255).collect();
        assert_eq!(unhex(&hex(&bytes)), Some(bytes));
        assert_eq!(hex(&[]), "");
        assert_eq!(unhex(""), Some(Vec::new()));
    }

    #[test]
    fn half_a_byte_or_a_stray_digit_is_not_hex() {
        assert_eq!(unhex("0"), None);
        assert_eq!(unhex("abc"), None);
        assert_eq!(unhex("0g"), None);
        assert_eq!(unhex("zz"), None);
        assert_eq!(unhex("0F"), None, "only lowercase is written");
        assert_eq!(unhex("ab"), Some(vec![0xab]));
    }

    #[test]
    fn every_event_round_trips_through_its_row() {
        let events = [
            Event::Prefix {
                prefix: prefix(),
                hash: prefix().hash(),
            },
            Event::Forked {
                child: "child".to_owned(),
                parent: "parent".to_owned(),
                at: 7,
                length: 9,
            },
            Event::Appended {
                bytes: b"+more".to_vec(),
                length: 11,
            },
        ];
        for event in events {
            let rows = rows_for([event.clone()]);
            assert_eq!(decode(&rows[0]).ok(), Some(event));
        }
    }

    #[test]
    fn a_row_that_is_not_an_event_is_corrupt() {
        let head = format!("{} {}", hex(&prefix().bytes()), hex(&prefix().hash()));
        let rows = [
            ("unknown", ""),
            ("prefix", ""),
            ("prefix", "00"),
            ("prefix", "zz 00"),
            ("prefix", &format!("{head} 00")),
            ("prefix", &format!("{} {}", head, "0000")),
            ("forked", ""),
            ("forked", "00 00 1"),
            ("forked", "00 ff 1 1"),
            ("forked", "00 00 x 1"),
            ("forked", "00 00 1 x"),
            ("forked", "00 00 1 1 1"),
            ("appended", ""),
            ("appended", "zz 1"),
            ("appended", "00 x"),
        ];
        for (kind, payload) in rows {
            let stored = StoredEvent {
                version: 1,
                kind: kind.to_owned(),
                payload: payload.to_owned(),
            };
            assert!(
                matches!(decode(&stored), Err(Error::Corrupt)),
                "{kind} {payload:?}"
            );
        }
    }

    #[test]
    fn a_stream_reads_back_into_its_head() -> TestResult {
        let (created_head, created_events) = accepted(decide(
            &Recorded::default(),
            Command::Create { prefix: prefix() },
        ))?;
        let mut rows = rows_for(created_events);
        assert_eq!(fold(&rows)?.head, Some(created_head));

        rows.extend(rows_for([Event::Appended {
            bytes: b"+more".to_vec(),
            length: 11,
        }]));
        let fold = fold(&rows)?;
        let head = fold.head.ok_or("a head")?;
        assert_eq!(head.length, 11);
        assert_eq!(head.versions, 2);
        assert_eq!(head.prefix, prefix());
        assert_eq!(fold.lengths, vec![6, 11], "the length at each version");
        Ok(())
    }

    #[test]
    fn a_forked_stream_reads_back_into_a_forked_head() -> TestResult {
        let mut rows = rows_for([
            Event::Forked {
                child: "child".to_owned(),
                parent: "parent".to_owned(),
                at: 2,
                length: 7,
            },
            Event::Prefix {
                prefix: prefix(),
                hash: prefix().hash(),
            },
            Event::Appended {
                bytes: b"+more".to_vec(),
                length: 12,
            },
        ]);
        let read = fold(&rows)?;
        let head = read.head.ok_or("a head")?;
        assert_eq!(read.lengths, vec![7, 7, 12]);
        assert_eq!(head.length, 12);
        assert_eq!(head.versions, 3);
        assert_eq!(
            head.fork,
            Some(ForkPoint {
                parent: "parent".to_owned(),
                at: 2,
            })
        );

        // A stream with no head event is a stream without a head.
        rows.retain(|row| row.kind != "prefix");
        assert!(matches!(fold(&rows), Err(Error::Corrupt)));
        Ok(())
    }

    #[test]
    fn an_empty_stream_has_no_head() -> TestResult {
        let fold = fold(&[])?;
        assert_eq!(fold.head, None);
        assert_eq!(fold.lengths, Vec::<u64>::new());
        Ok(())
    }

    #[test]
    fn events_in_the_wrong_place_are_corrupt() {
        let head = Event::Prefix {
            prefix: prefix(),
            hash: prefix().hash(),
        };
        let forked = Event::Forked {
            child: "child".to_owned(),
            parent: "parent".to_owned(),
            at: 1,
            length: 6,
        };
        let appended = Event::Appended {
            bytes: b"+more".to_vec(),
            length: 11,
        };
        let cases = [
            // A second head event on a created stream.
            vec![head.clone(), head.clone()],
            // An append before any head or fork.
            vec![appended.clone()],
            // An append after a bare fork, before its head event.
            vec![forked.clone(), appended],
            // A second fork event.
            vec![forked.clone(), forked.clone()],
            // A head event first, then a fork event.
            vec![head.clone(), forked.clone()],
            // A fork, its head, and then the head again.
            vec![forked, head.clone(), head],
            // An append whose recorded length is not the one it leads to.
            vec![
                Event::Prefix {
                    prefix: prefix(),
                    hash: prefix().hash(),
                },
                Event::Appended {
                    bytes: b"+more".to_vec(),
                    length: 12,
                },
            ],
        ];
        for case in cases {
            assert!(
                matches!(fold(&rows_for(case.clone())), Err(Error::Corrupt)),
                "{case:?}"
            );
        }
    }

    #[test]
    fn every_accepted_command_folds_to_its_own_head() -> TestResult {
        let head = created(prefix());
        let decisions = [
            (
                Vec::new(),
                decide(&Recorded::default(), Command::Create { prefix: prefix() }),
            ),
            (
                Vec::new(),
                decide(
                    &parent(head.clone(), vec![6]),
                    Command::Fork {
                        child: "child".to_owned(),
                        parent: "parent".to_owned(),
                        at: 1,
                        prefix: prefix(),
                    },
                ),
            ),
            (
                rows_for([Event::Prefix {
                    prefix: prefix(),
                    hash: prefix().hash(),
                }]),
                decide(
                    &Recorded {
                        target: Some(head),
                        parent: None,
                    },
                    Command::Append {
                        bytes: b"+more".to_vec(),
                    },
                ),
            ),
        ];
        for (mut rows, decision) in decisions {
            let (reached, events) = accepted(decision)?;
            rows.extend(rows_for(events));
            assert_eq!(fold(&rows)?.head, Some(reached));
        }
        Ok(())
    }

    #[test]
    fn every_refusal_says_what_it_refused() {
        let messages = [
            (Refusal::AlreadyUsed, "the history already has events"),
            (Refusal::UnknownParent, "the parent history has no events"),
            (
                Refusal::MissingVersion,
                "the parent history lacks that version",
            ),
            (
                Refusal::HashMismatch,
                "the head token differs from the parent's",
            ),
            (
                Refusal::PrefixMismatch,
                "the head bytes differ from the parent's",
            ),
            (Refusal::NoPrefix, "the history has no head to append after"),
        ];
        for (reason, message) in messages {
            assert_eq!(reason.to_string(), message);
        }
    }

    #[test]
    fn a_refusal_explains_itself() {
        let reasons = [
            Refusal::AlreadyUsed,
            Refusal::UnknownParent,
            Refusal::MissingVersion,
            Refusal::HashMismatch,
            Refusal::PrefixMismatch,
            Refusal::NoPrefix,
        ];
        for reason in reasons {
            let error = Error::Refused(reason);
            assert!(error.to_string().contains("refused"), "{reason:?}");
            assert!(error.source().is_none());
        }
        assert!(Error::Missing.to_string().contains("no events"));
        assert!(Error::Corrupt.to_string().contains("cannot be read back"));
        let error = Error::from(eventstore::Error::Append(
            eventstore::AppendError::CommandReused,
        ));
        assert!(error.to_string().contains("event store"));
        assert!(error.source().is_some());
    }
}

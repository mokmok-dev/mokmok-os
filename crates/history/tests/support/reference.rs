//! A hand-written transcription of the history rules, independent of `history::decide`.

use std::collections::BTreeMap;

use history::{ForkPoint, Head, Prefix, Refusal};

/// The head of one history and the length it had at each of its versions.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Written {
    /// The head the history ends at.
    head: Head,
    /// The length after each event, oldest first.
    lengths: Vec<u64>,
}

/// What the streams of every history would record, folded by hand.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Reference {
    /// Every history that has events, keyed by its identifier.
    histories: BTreeMap<String, Written>,
}

/// A byte count as the `u64` an event records.
fn size(length: usize) -> u64 {
    u64::try_from(length).unwrap_or(u64::MAX)
}

impl Reference {
    /// Record `prefix` as the head of a new history.
    ///
    /// # Errors
    ///
    /// Returns [`Refusal::AlreadyUsed`] when the history already has events.
    pub fn create(&mut self, id: &str, prefix: Prefix) -> Result<Head, Refusal> {
        if self.histories.contains_key(id) {
            return Err(Refusal::AlreadyUsed);
        }
        let length = size(prefix.history.len());
        let head = Head {
            hash: prefix.hash(),
            fork: None,
            length,
            prefix,
            versions: 1,
        };
        self.histories.insert(
            id.to_owned(),
            Written {
                head: head.clone(),
                lengths: vec![length],
            },
        );
        Ok(head)
    }

    /// Start `child` from version `at` of `parent`.
    ///
    /// # Errors
    ///
    /// Returns the refusal the rules ask for, in the order the rules ask for it.
    pub fn fork(
        &mut self,
        child: &str,
        parent: &str,
        at: u64,
        prefix: Prefix,
    ) -> Result<Head, Refusal> {
        if self.histories.contains_key(child) {
            return Err(Refusal::AlreadyUsed);
        }
        let Some(source) = self.histories.get(parent) else {
            return Err(Refusal::UnknownParent);
        };
        let shared = usize::try_from(at)
            .ok()
            .and_then(|version| version.checked_sub(1))
            .and_then(|index| source.lengths.get(index));
        let Some(shared) = shared else {
            return Err(Refusal::MissingVersion);
        };
        let shared = *shared;
        if source.head.hash != prefix.hash() {
            return Err(Refusal::HashMismatch);
        }
        if source.head.prefix != prefix {
            return Err(Refusal::PrefixMismatch);
        }
        let head = Head {
            hash: prefix.hash(),
            fork: Some(ForkPoint {
                parent: parent.to_owned(),
                at,
            }),
            length: shared,
            prefix,
            versions: 2,
        };
        self.histories.insert(
            child.to_owned(),
            Written {
                head: head.clone(),
                lengths: vec![shared, shared],
            },
        );
        Ok(head)
    }

    /// Append `bytes` after the head of `id`.
    ///
    /// # Errors
    ///
    /// Returns [`Refusal::NoPrefix`] when the history has no events.
    pub fn append(&mut self, id: &str, bytes: &[u8]) -> Result<Head, Refusal> {
        let Some(written) = self.histories.get_mut(id) else {
            return Err(Refusal::NoPrefix);
        };
        let length = written.head.length + size(bytes.len());
        written.head = Head {
            length,
            versions: written.head.versions + 1,
            ..written.head.clone()
        };
        written.lengths.push(length);
        Ok(written.head.clone())
    }

    /// The head of `id`, `None` when it has no events.
    #[must_use]
    pub fn head(&self, id: &str) -> Option<Head> {
        self.histories.get(id).map(|written| written.head.clone())
    }
}

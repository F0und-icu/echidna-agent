//! Per-input workbench grants. Only card text enters the selector capture.
//! A saved capture never restores the right to read its source excerpts.

use crate::domain::session::TaskMemoryDocument;
use crate::ports::context_read::ContextReadStatus;

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct KnowledgeGrant {
    cards: Vec<Entry>,
    sources: Vec<Entry>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: String,
    content: String,
}

impl Entry {
    fn revision(&self) -> String {
        blake3::hash(self.content.as_bytes()).to_hex().to_string()
    }
}

impl KnowledgeGrant {
    pub(super) fn valid(&self, isolation: Option<super::MapIsolation>) -> bool {
        match isolation {
            Some(super::MapIsolation::Independent) => {
                return self.cards.is_empty() && self.sources.is_empty();
            }
            Some(super::MapIsolation::EvidenceOnly)
                if self.cards.iter().any(|card| !card.id.starts_with("E-"))
                    || self
                        .sources
                        .iter()
                        .any(|source| !self.cards.iter().any(|card| card.id == source.id)) =>
            {
                return false;
            }
            _ => {}
        }
        let valid_entries = |entries: &[Entry], limit: usize| {
            let mut ids = std::collections::BTreeSet::new();
            entries.iter().all(|row| {
                TaskMemoryDocument::valid_knowledge_id(&row.id)
                    && ids.insert(&row.id)
                    && !row.content.trim().is_empty()
                    && row.content.len() <= limit
            })
        };
        self.cards.len() <= TaskMemoryDocument::CARD_LIMIT
            && self.sources.len() <= self.cards.len() * 3
            && valid_entries(&self.cards, TaskMemoryDocument::CARD_BYTES)
            && valid_entries(&self.sources, 9 * 1024)
            && self.sources.iter().all(|entry| entry.id.starts_with("E-"))
    }

    pub(super) fn cards(&self) -> impl Iterator<Item = TaskMemoryDocument> + '_ {
        self.cards
            .iter()
            .map(|entry| TaskMemoryDocument::Knowledge {
                knowledge_id: entry.id.clone(),
                revision: entry.revision(),
                content: entry.content.clone(),
            })
    }

    pub(super) fn read(&self, key: &str) -> Result<(&str, String), ContextReadStatus> {
        // A standalone evidence card and its source share an ID. The short
        // reference opens the source. A pinned revision identifies either.
        let (id, expected) = key
            .split_once(':')
            .map_or((key, None), |(id, rev)| (id, Some(rev)));
        let mut status = ContextReadStatus::NotFound;
        for entry in self
            .sources
            .iter()
            .chain(&self.cards)
            .filter(|entry| entry.id == id)
        {
            let revision = entry.revision();
            if expected.is_none_or(|hash| hash == revision) {
                return Ok((&entry.content, revision));
            }
            status = ContextReadStatus::Stale;
        }
        Err(status)
    }
}

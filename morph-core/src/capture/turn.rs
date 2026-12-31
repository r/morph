//! A harness may retry a delivery after it has lost the receipt. The key
//! identifies the source occurrence, never the prompt's contents. Store only
//! hashes in the local delivery ledger, never a second copy of the transcript.

use super::{append_pending_session, read_pending_sessions};
use crate::record::{record_delivery, ConversationMessage};
use crate::{Hash, MorphError, MorphObject, Store};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

type Parameters = BTreeMap<String, Value>;

#[derive(Default)]
pub struct SourceIds {
    pub session_id: Option<String>,
    pub turn_id: Option<String>,
    pub revision: Option<u64>,
}

impl SourceIds {
    /// Flags and the stdin envelope are equivalent sources of identity.
    /// A contradictory ID would make it possible to acknowledge the wrong turn.
    fn apply(self, parameters: &mut Parameters) -> Result<(), MorphError> {
        for (key, value) in [
            ("session_id", self.session_id.map(Value::from)),
            ("turn_id", self.turn_id.map(Value::from)),
            ("revision", self.revision.map(Value::from)),
        ] {
            if let Some(value) = value {
                if parameters.get(key).is_some_and(|v| *v != value) {
                    return Err(MorphError::Other(format!("conflicting {key} values")));
                }
                parameters.insert(key.into(), value);
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct Submission {
    pub run: Hash,
    pub queued: bool,
    pub replayed: bool,
}

impl Submission {
    pub fn receipt(&self, store: &dyn Store) -> Result<Value, MorphError> {
        let mut receipt = crate::record::session_receipt(store, self.run, self.queued)?;
        receipt["replayed"] = self.replayed.into();
        Ok(receipt)
    }
}

#[derive(Serialize, Deserialize)]
struct Delivery {
    fingerprint: String,
    run: Hash,
    queued_once: bool,
}

fn read_delivery(path: &Path) -> Result<Option<Delivery>, MorphError> {
    match std::fs::read(path) {
        Ok(json) => serde_json::from_slice(&json)
            .map(Some)
            .map_err(|e| MorphError::Serialization(format!("invalid delivery receipt: {e}"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn identifier<'a>(params: &'a Parameters, name: &str) -> Result<&'a str, MorphError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| MorphError::Other(format!("a turn requires a nonempty {name}")))
}

pub(super) fn fingerprint(data: &impl Serialize) -> Result<String, MorphError> {
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, data).map_err(|e| MorphError::Serialization(e.to_string()))?;
    Ok(hex::encode(hash.finalize()))
}

/// Submit one turn or an ordered delta to it. Unkeyed recordings are
/// independent observations even if they have identical text.
pub fn submit(
    store: &dyn Store,
    morph_dir: &Path,
    messages: &[ConversationMessage],
    model: Option<&str>,
    agent: Option<&str>,
    mut parameters: Parameters,
    ids: SourceIds,
) -> Result<Submission, MorphError> {
    if messages.is_empty() {
        return Err(MorphError::Other("expected at least one message".into()));
    }
    ids.apply(&mut parameters)?;
    if !parameters.contains_key("turn_id") {
        if parameters.contains_key("revision") {
            return Err(MorphError::Other("revision requires turn_id".into()));
        }
        let run = record_delivery(store, Some(morph_dir), messages, model, agent, parameters)?;
        append_pending_session(morph_dir, &run)?;
        return Ok(Submission {
            run,
            queued: true,
            replayed: false,
        });
    }

    let key = fingerprint(&(
        agent.unwrap_or("unknown"),
        identifier(&parameters, "session_id")?,
        parameters.get("subagent_id"),
        identifier(&parameters, "turn_id")?,
    ))?;
    let revision = parameters
        .entry("revision".into())
        .or_insert(0.into())
        .as_u64()
        .ok_or_else(|| MorphError::Other("revision must be a nonnegative integer".into()))?;
    let fingerprint = fingerprint(&(model, &parameters, messages))?;
    let dir = morph_dir.join("hooks/turns").join(key);
    std::fs::create_dir_all(&dir)?;
    let _guard = super::lock_file(&dir.join("lock"))?;
    let path = dir.join(format!("{revision}.json"));

    if let Some(mut delivery) = read_delivery(&path)? {
        if delivery.fingerprint != fingerprint {
            return Err(MorphError::Other(format!(
                "different data already recorded for this turn at revision {revision}. Use a new turn ID or send the next delta"
            )));
        }
        let run = delivery.run;
        let MorphObject::Run(stored) = store.get(&run)? else {
            return Err(MorphError::Other(format!(
                "receipt {run} does not point to a run"
            )));
        };
        if store.is_forgotten(&Hash::from_hex(&stored.trace)?)? {
            return Err(MorphError::Other(format!(
                "trace for receipt {run} was forgotten"
            )));
        }
        crate::commit::verified_run(store, &run)?;
        // A crash between persisting the receipt and the queue entry is
        // recoverable without reattaching an already committed turn.
        if !delivery.queued_once {
            super::enqueue_unattached(store, morph_dir, &run)?;
            delivery.queued_once = true;
            super::atomic_json(&path, &delivery)?;
        }
        return Ok(Submission {
            run,
            replayed: true,
            queued: read_pending_sessions(morph_dir)?.contains(&run),
        });
    }
    if let Some(prev) = revision.checked_sub(1) {
        let earlier = read_delivery(&dir.join(format!("{prev}.json")))?
            .filter(|d| d.queued_once)
            .ok_or_else(|| MorphError::Other(format!("submit turn revision {prev} first")))?;
        let prior = Value::from(earlier.run.to_string());
        if parameters
            .insert("previous_run".into(), prior.clone())
            .is_some_and(|v| v != prior)
        {
            return Err(MorphError::Other(
                "previous_run conflicts with prior revision".into(),
            ));
        }
    }
    let run = record_delivery(store, Some(morph_dir), messages, model, agent, parameters)?;
    let mut delivery = Delivery {
        run,
        fingerprint,
        queued_once: false,
    };
    super::atomic_json(&path, &delivery)?;
    append_pending_session(morph_dir, &run)?;
    delivery.queued_once = true;
    super::atomic_json(&path, &delivery)?;
    Ok(Submission {
        run,
        replayed: false,
        queued: true,
    })
}

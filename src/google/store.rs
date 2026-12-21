//! Scoped Keychain persistence for the Google credential inventory.
//!
//! Ownership: the provider lead owns `src/google/`; this file is the store worker's whole
//! contribution (2026-12-20).
//!
//! # Namespaces
//!
//! One desktop client owns the original store, [`SERVICE`]: the namespace the single-client
//! build wrote. Every other client gets its own service, [`CLIENT_PREFIX`] followed by the
//! digest of its public client id. A namespace is independent: it has its own collection
//! item, its own cleanup plan and its own credentials, and a client can neither read nor
//! delete another client's bytes. The name is derived from the id alone, so it is stable
//! across restarts and never spells the id. Selecting the namespace is the provider's job;
//! this module only serves the service it is constructed with.
//!
//! # What is stored
//!
//! One generic-password item per namespace, in that namespace's own Keychain service, under
//! the account name `google.oauth.tokens`. In the original store the service is [`SERVICE`]
//! (`com.skeptomenos.meetingshield.rune.keychain`). That is Swift
//! `GoogleOAuthClient.tokenCollectionKey`, with the service name changed so the Rune build
//! cannot read, alter or delete the credentials of the installed Swift app. Everything the
//! person signed in to through that client is inside that one opaque payload.
//!
//! The payload keeps Swift's `GoogleOAuthTokenCollection` shape, so a Swift build pointed
//! at the same service decodes it: `{"tokens":[{"accessToken","refreshToken","expiresAt",
//! "scope","tokenType","accountID","accountDisplayName"}]}`. `expiresAt` is seconds since
//! 2001-01-01T00:00:00Z, because Swift's `JSONEncoder` writes `Date` that way.
//! `refreshToken` is omitted when the account has none, which is Swift's `nil`.
//!
//! One field is this build's own: `pendingLegacyItems`, the cleanup plan described below.
//! It is omitted when empty, and Swift's `JSONDecoder` ignores keys it does not declare, so
//! a Swift build still reads the payload.
//!
//! # Recovery of earlier layouts
//!
//! The same three item layouts Swift wrote are read, in Swift's order:
//!
//! 1. `google.oauth.tokens` — the collection above.
//! 2. `google.oauth.tokens.index` — `{"accountIDs":[…]}`, with one
//!    `google.oauth.token.<first 16 hex of sha256(accountID)>` item per account. An item
//!    whose own `accountID` differs from the index entry is refused, not guessed at.
//! 3. `google.oauth.token` — the oldest single item.
//!
//! Recovery is strict: a payload that exists but does not decode, a duplicate account, an
//! index entry without its item, or a misfiled item is [`super::Error::Storage`]. The
//! previous in-memory inventory then survives, because a failed load publishes nothing.
//! A credential with no `accountID` is not published: it belongs to no account, and the
//! provider contract has no bind step to attach it to one. It is also never destroyed —
//! see "Records this build cannot address" below.
//!
//! A save writes the collection — including the cleanup plan it still owes — and then
//! deletes the older items with best effort. A failed cleanup is not a failed save: the
//! collection wins on the next load, exactly as in Swift.
//!
//! # Records this build cannot address
//!
//! [`super::Token`] is keyed by account, so a stored record with no usable `accountID`
//! cannot appear in the published inventory. Writing the collection from that inventory
//! alone would destroy it, and deleting the prior item that held it would destroy it
//! sooner. Swift keeps such a token in its collection and offers to bind it; a save here
//! therefore carries every unaddressed record forward into the new collection, from the
//! collection itself and from every legacy item it inspects. `load` still does not publish
//! it, and no code path removes it, so the bytes survive for a build that can bind them.
//! A record reaches a save from more than one item while a delete is failing, so a carried
//! record is recorded once, by whole-record identity.
//!
//! Two consequences follow, and both are deliberate:
//!
//! - `save` reads the collection it is about to replace. If that item cannot be read or
//!   decoded, the save is [`super::Error::Storage`] and nothing is written: those bytes
//!   may hold a credential this build cannot account for.
//! - There is no purge for an unaddressed record in this store. Rune's provider exposes
//!   removal per account, not a whole-inventory clear (Swift's `clearToken`), so an empty
//!   inventory save keeps the unaddressed records it carries. A future clear needs its own
//!   method that says so.
//!
//! # Cleanup of earlier items, durably
//!
//! Every cleanup pass inspects before it deletes, because a delete is the only irreversible
//! step here. An item is deleted only when this build read it and decoded it and found an
//! account for it; a credential with no account is carried into the collection first.
//!
//! - The prior index is inspected first: its account ids are the only record of the
//!   per-account items. An index this build cannot read or decode is kept. So is an index
//!   that names an item this build kept.
//! - Every per-account item and the oldest single item are inspected the same way. Bytes
//!   this build cannot decode are kept, not deleted: this decoder is narrower than Swift's,
//!   so a decode failure may be a gap here rather than corrupt data.
//! - The plan — every legacy item name this build still owns — is written into the
//!   collection item as `pendingLegacyItems` *before* the first delete, then cleared once
//!   nothing is owed. A failed delete, or a process that stops mid-cleanup, is therefore
//!   retried on load or save, in any later process, even when the index that named the
//!   items is gone. Swift's `pendingLegacyKeys` covers the same case in memory only.
//! - A stored plan is data, not authority: only the three legacy names are honoured
//!   ([`legacy_item`]). Each pass checks up to [`MAX_PENDING`] account items, plus the
//!   index and single item. Failed items move behind the unvisited ones. A plan cannot name the
//!   collection item itself or anything else in the service.
//!
//! Nothing here is reported to the caller: [`super::Store`] has no cleanup failure channel,
//! and Swift's corresponding case is a retryable warning rather than a failed save.
//!
//! # Scope and privacy
//!
//! - The service is this build's own; [`SERVICE`] must never carry the Swift service name.
//! - Items are written to the non-synchronized Keychain store, so a credential stays on
//!   this Mac and never reaches iCloud Keychain.
//! - Swift marks its items `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`.
//!   `security-framework` 3 exposes no accessibility setter, so an item takes the
//!   platform default, `kSecAttrAccessibleWhenUnlocked` — stricter than Swift's value.
//!   The app reads credentials only inside an unlocked user session, so this costs
//!   nothing and narrows exposure.
//! - [`super::Token`] has no `Debug`. No error carries a payload, a token, a refresh token
//!   or a Keychain status. Nothing here logs.
//!
//! # Failure rules
//!
//! - No collection, no prior layout: empty inventory, no error.
//! - Unreadable, undecodable or ambiguous payload: [`super::Error::Storage`], nothing
//!   written.
//! - A save validates before it writes. A map key that is empty or differs from
//!   `token.account.id` is [`super::Error::Storage`], and the previous item is untouched.
//!   One Keychain update replaces one item, so a reader sees the old inventory or the new.
//! - A save also refuses when the collection it would replace cannot be read or decoded, so
//!   it never discards a record it cannot address.
//! - An empty map writes `{"tokens":[]}` when there is nothing to carry forward: removal
//!   stays local and explicit, as in Swift's `clearToken`. With an unaddressed record in
//!   the collection, the write keeps that record.
//! - A save writes the collection before it deletes anything, and writes it again only when
//!   a delete succeeded. A bookkeeping write that fails is not a failed save: the plan stays
//!   in place for the next recovery or save.
//!
//! # Construction
//!
//! [`Keychain::new`] is the original store, the namespace of the client that owns it.
//! [`Keychain::for_client`] is one client's own namespace. Tests never build either: they
//! inject an in-memory [`Bytes`] backend, so no test touches the host Keychain.
//!
//! This file expects these sibling shapes, from
//! `_planning/plans/rune-google-contract.md`:
//!
//! ```ignore
//! pub enum Error { …, Storage, … }                  // Copy + Debug + Eq
//! pub struct Token {                                // Clone, no Debug
//!     pub account: shield_engine::sync::Account,
//!     pub access: String, pub refresh: String,
//!     pub expires_at: i64, pub scope: String,
//! }
//! pub trait Store {
//!     fn load(&self) -> Result<BTreeMap<String, Token>, Error>;
//!     fn save(&self, tokens: &BTreeMap<String, Token>) -> Result<(), Error>;
//! }
//! ```

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use shield_engine::sync::Account;

#[cfg(target_os = "macos")]
use security_framework::passwords::{
    PasswordOptions, delete_generic_password_options, generic_password,
    set_generic_password_options,
};

/// The Keychain service this build owns, and the namespace of the original store. Never the
/// Swift app's service.
pub(super) const SERVICE: &str = "com.skeptomenos.meetingshield.rune.keychain";

/// The prefix of one client's own namespace. Never the original store.
const CLIENT_PREFIX: &str = "com.skeptomenos.meetingshield.rune.keychain.client.";

/// The collection item: Swift's `tokenCollectionKey`.
const COLLECTION: &str = "google.oauth.tokens";
/// The prior per-account index: Swift's `tokenIndexKey`.
const PRIOR_INDEX: &str = "google.oauth.tokens.index";
/// The oldest single-token item: Swift's `legacyTokenKey`.
const PRIOR_SINGLE: &str = "google.oauth.token";
/// The account-name prefix of the prior per-account items.
const PRIOR_ACCOUNT_PREFIX: &str = "google.oauth.token.";
/// Google's token type. Swift decodes it as a required field, so the payload carries it.
const BEARER: &str = "Bearer";

/// Swift's reference date, 2001-01-01T00:00:00Z, in Unix seconds.
const REFERENCE_EPOCH: i64 = 978_307_200;
/// The largest integer an `f64` carries exactly. The payload stores the expiry as a number.
const EXACT_LIMIT: i64 = 1 << 53;
/// Bound retry I/O per pass, keeping the rest of the plan for subsequent saves.
const MAX_PENDING: usize = 64;
/// `errSecItemNotFound`.
#[cfg(target_os = "macos")]
const ITEM_NOT_FOUND: i32 = -25300;

/// The Keychain operations this store needs, as bytes.
///
/// One implementation reaches the system Keychain; tests implement it in memory. The
/// service travels with every call, so a test can prove which service and account names
/// were used.
trait Bytes: Send + Sync {
    fn read(&self, service: &str, account: &str) -> Result<Option<Vec<u8>>, super::Error>;
    fn write(&self, service: &str, account: &str, payload: &[u8]) -> Result<(), super::Error>;
    fn delete(&self, service: &str, account: &str) -> Result<(), super::Error>;
}

/// The system Keychain: generic passwords in the service this build owns.
#[cfg(target_os = "macos")]
struct SystemBytes;

#[cfg(target_os = "macos")]
impl Bytes for SystemBytes {
    fn read(&self, service: &str, account: &str) -> Result<Option<Vec<u8>>, super::Error> {
        let mut options = PasswordOptions::new_generic_password(service, account);
        options.set_access_synchronized(Some(false));
        match generic_password(options) {
            Ok(payload) => Ok(Some(payload)),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(None),
            Err(_) => Err(super::Error::Storage),
        }
    }

    fn write(&self, service: &str, account: &str, payload: &[u8]) -> Result<(), super::Error> {
        let mut options = PasswordOptions::new_generic_password(service, account);
        options.set_access_synchronized(Some(false));
        options.set_label("Meeting Shield Google credential");
        set_generic_password_options(payload, options).map_err(|_| super::Error::Storage)
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), super::Error> {
        let mut options = PasswordOptions::new_generic_password(service, account);
        options.set_access_synchronized(Some(false));
        match delete_generic_password_options(options) {
            Ok(()) => Ok(()),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(()),
            Err(_) => Err(super::Error::Storage),
        }
    }
}

/// The credential inventory in this build's scoped Keychain service.
pub(super) struct Keychain {
    service: String,
    bytes: Box<dyn Bytes>,
}

/// The service of one client's own namespace, derived from its public client id.
///
/// The digest keeps the name stable across restarts and keeps the id out of the service
/// list. Two ids that differ anywhere differ here.
fn client_service(client: &str) -> String {
    let digest = Sha256::digest(client.trim().as_bytes());
    let suffix: String = digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{CLIENT_PREFIX}{suffix}")
}

impl Keychain {
    /// The original store: the namespace of the single-client build.
    #[cfg(target_os = "macos")]
    pub(super) fn new() -> Self {
        Self {
            service: SERVICE.to_owned(),
            bytes: Box::new(SystemBytes),
        }
    }

    /// One client's own namespace: this client's credentials, and no other client's.
    #[cfg(target_os = "macos")]
    pub(super) fn for_client(client: &str) -> Self {
        Self {
            service: client_service(client),
            bytes: Box::new(SystemBytes),
        }
    }

    /// The stored collection, when it is readable and decodable.
    ///
    /// A payload this build cannot read or decode is an error: the caller is about to
    /// replace bytes that may hold a credential it cannot account for.
    fn stored(&self) -> Result<Option<Stored>, super::Error> {
        match self.bytes.read(&self.service, COLLECTION)? {
            Some(payload) => Ok(Some(decode(&payload)?)),
            None => Ok(None),
        }
    }

    /// Write the collection and, with it, every legacy item name this build still owns.
    ///
    /// One Keychain update replaces one item, so the plan and the inventory land together.
    fn write(&self, records: &[Record], owned: &[String]) -> Result<(), super::Error> {
        let stored = Stored {
            tokens: records.to_vec(),
            pending: owned.to_vec(),
        };
        let payload = serde_json::to_vec(&stored).map_err(|_| super::Error::Storage)?;
        self.bytes.write(&self.service, COLLECTION, &payload)
    }

    /// What one cleanup pass found in the prior account index.
    ///
    /// The index is inspected first: its account ids are the only way to name the
    /// per-account items. An index this pass cannot read or decode is kept, because the
    /// bytes may still name credentials this build cannot enumerate.
    fn inspect_index(&self) -> IndexInspection {
        match self.bytes.read(&self.service, PRIOR_INDEX) {
            Ok(Some(payload)) => match decode::<PriorIndex>(&payload) {
                Ok(index) => IndexInspection::Accounts(index.account_ids),
                Err(_) => IndexInspection::Kept,
            },
            Ok(None) => IndexInspection::Absent,
            Err(_) => IndexInspection::Kept,
        }
    }

    /// What one legacy item holds, before cleanup may delete it.
    ///
    /// This build decodes a narrower shape than the Swift build wrote, so bytes it cannot
    /// decode are not proven corrupt: they are kept. An item that cannot be read is kept
    /// for the same reason. Only an item whose content is understood is deleted, and a
    /// credential with no account is carried into the collection first.
    fn inspect_item(&self, name: &str) -> LegacyItem {
        match self.bytes.read(&self.service, name) {
            Ok(None) => LegacyItem::Absent,
            Ok(Some(payload)) => match decode::<Record>(&payload) {
                Ok(record) if record.unaddressed() => LegacyItem::Unaddressed(record),
                Ok(record)
                    if name == PRIOR_SINGLE
                        || record
                            .account()
                            .is_some_and(|id| prior_account_item(id) == name) =>
                {
                    LegacyItem::Disposable
                }
                Ok(_) => LegacyItem::Kept,
                Err(_) => LegacyItem::Kept,
            },
            Err(_) => LegacyItem::Kept,
        }
    }

    /// Save carries forward records the public inventory cannot represent.
    fn save_with_cleanup(
        &self,
        tokens: &BTreeMap<String, super::Token>,
    ) -> Result<(), super::Error> {
        let mut records = to_records(tokens)?;
        let mut pending = Vec::new();
        if let Some(stored) = self.stored()? {
            for record in stored.tokens {
                if record.unaddressed() {
                    carry(&mut records, record);
                }
            }
            pending = stored.pending;
        }
        pending.extend(tokens.keys().map(|id| prior_account_item(id)));
        pending.extend([PRIOR_INDEX.to_owned(), PRIOR_SINGLE.to_owned()]);
        self.cleanup(records, pending, None)
    }

    /// Recovery only updates the plan in a validated collection. Never rebuild its
    /// credentials from the published subset, or discover unrelated legacy items.
    fn cleanup(
        &self,
        mut records: Vec<Record>,
        pending: Vec<String>,
        recovery: Option<&[u8]>,
    ) -> Result<(), super::Error> {
        let mut seen = BTreeSet::new();
        let mut queue: Vec<_> = pending
            .into_iter()
            .filter(|name| legacy_item(name) && seen.insert(name.clone()))
            .collect();
        if recovery.is_some() && queue.is_empty() {
            return Ok(());
        }
        let index = if seen.contains(PRIOR_INDEX) {
            self.inspect_index()
        } else {
            IndexInspection::Absent
        };
        let index_names: BTreeSet<String> = match &index {
            IndexInspection::Accounts(account_ids) => account_ids
                .iter()
                .map(|id| prior_account_item(id))
                .collect(),
            IndexInspection::Absent | IndexInspection::Kept => BTreeSet::new(),
        };
        let original = queue.clone();
        queue.extend(
            index_names
                .iter()
                .filter(|name| seen.insert((*name).clone()))
                .cloned(),
        );
        let mut deferred = Vec::new();
        let mut attempted = Vec::new();
        let mut deletable = BTreeSet::new();
        let mut budget = MAX_PENDING;
        let mut keep_index = false;
        for name in queue {
            if name == PRIOR_INDEX {
                continue;
            }
            if name != PRIOR_SINGLE {
                if budget == 0 {
                    deferred.push(name);
                    continue;
                }
                budget -= 1;
            }
            match self.inspect_item(&name) {
                LegacyItem::Absent => continue,
                LegacyItem::Disposable => {
                    deletable.insert(name.clone());
                }
                LegacyItem::Unaddressed(record) => {
                    if recovery.is_none() {
                        carry(&mut records, record);
                        deletable.insert(name.clone());
                    } else if records.contains(&record) {
                        deletable.insert(name.clone());
                    } else {
                        keep_index |= index_names.contains(&name);
                    }
                }
                LegacyItem::Kept => {
                    keep_index |= index_names.contains(&name);
                }
            }
            attempted.push(name);
        }
        if !matches!(index, IndexInspection::Absent) {
            attempted.push(PRIOR_INDEX.to_owned());
            if !keep_index && matches!(index, IndexInspection::Accounts(_)) {
                deletable.insert(PRIOR_INDEX.to_owned());
            }
        }

        // Persist the rotation before deletion. A crash or failed bookkeeping
        // write leaves a safe, retryable queue, including newly indexed names.
        deferred.extend(attempted);
        let plan = deferred;
        let mut snapshot = recovery.map(<[u8]>::to_vec);
        let mut persist = |names: &[String]| -> Result<(), super::Error> {
            let Some(payload) = &mut snapshot else {
                return self.write(&records, names);
            };
            if self.bytes.read(&self.service, COLLECTION)?.as_ref() != Some(payload) {
                return Err(super::Error::Storage);
            }
            let mut value: serde_json::Value = decode(payload)?;
            let object = value.as_object_mut().ok_or(super::Error::Storage)?;
            if names.is_empty() {
                object.remove("pendingLegacyItems");
            } else {
                object.insert(
                    "pendingLegacyItems".into(),
                    serde_json::Value::from(names.to_vec()),
                );
            }
            *payload = serde_json::to_vec(&value).map_err(|_| super::Error::Storage)?;
            self.bytes.write(&self.service, COLLECTION, payload)
        };
        if recovery.is_none() || plan != original {
            persist(&plan)?;
        }
        let mut remaining = plan.clone();
        remaining.retain(|name| {
            !deletable.contains(name) || self.bytes.delete(&self.service, name).is_err()
        });
        if remaining != plan {
            let _ = persist(&remaining);
        }
        Ok(())
    }
}

impl super::Store for Keychain {
    fn load(&self) -> Result<BTreeMap<String, super::Token>, super::Error> {
        if let Some(payload) = self.bytes.read(&self.service, COLLECTION)? {
            let stored: Stored = decode(&payload)?;
            if stored.pending.is_empty() {
                return tokens_from(stored.tokens);
            }
            let inventory = tokens_from(stored.tokens.clone())?;
            let _ = self.cleanup(stored.tokens, stored.pending, Some(&payload));
            return Ok(inventory);
        }

        if let Some(payload) = self.bytes.read(&self.service, PRIOR_INDEX)? {
            let index: PriorIndex = decode(&payload)?;
            let mut records = Vec::with_capacity(index.account_ids.len());
            for account_id in index.account_ids {
                if account_id.is_empty() {
                    return Err(super::Error::Storage);
                }
                let payload = self
                    .bytes
                    .read(&self.service, &prior_account_item(&account_id))?
                    .ok_or(super::Error::Storage)?;
                let record: Record = decode(&payload)?;
                if record.account_id.as_deref() != Some(account_id.as_str()) {
                    return Err(super::Error::Storage);
                }
                records.push(record);
            }
            if !records.is_empty() {
                return tokens_from(records);
            }
        }

        if let Some(payload) = self.bytes.read(&self.service, PRIOR_SINGLE)? {
            let record: Record = decode(&payload)?;
            return tokens_from(vec![record]);
        }

        Ok(BTreeMap::new())
    }

    fn save(&self, tokens: &BTreeMap<String, super::Token>) -> Result<(), super::Error> {
        self.save_with_cleanup(tokens)
    }
}

/// What one cleanup pass found in the prior account index.
///
/// The index is the only record of the per-account items, so an index this pass cannot read
/// or decode is kept instead of deleted.
enum IndexInspection {
    Absent,
    Accounts(Vec<String>),
    Kept,
}

/// What one cleanup pass found in one legacy item it planned to delete.
enum LegacyItem {
    Absent,
    /// A credential with a usable account id: the collection supersedes it.
    Disposable,
    /// A credential with no usable account id: carried into the collection, then deleted.
    Unaddressed(Record),
    /// Present but unreadable or not decodable: kept, and it keeps the index that names it.
    Kept,
}

/// Add a carried credential once.
///
/// The same record can reach a save from the collection and from the item it still sits in,
/// so identity is the whole record: a failed delete must not duplicate it.
fn carry(residue: &mut Vec<Record>, record: Record) {
    if !residue.contains(&record) {
        residue.push(record);
    }
}

/// Whether a stored name is one of the legacy items this build may delete.
///
/// The plan travels inside the collection, which is data on disk and Keychain state, not a
/// trusted list. Only the three legacy shapes are accepted: the index, the oldest single
/// item, and `google.oauth.token.` followed by exactly 16 lowercase hex characters.
fn legacy_item(name: &str) -> bool {
    if name == PRIOR_INDEX || name == PRIOR_SINGLE {
        return true;
    }
    name.strip_prefix(PRIOR_ACCOUNT_PREFIX)
        .is_some_and(|suffix| {
            suffix.len() == 16
                && suffix
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
}

impl Record {
    /// The account id, when this record names one this build can address.
    fn account(&self) -> Option<&str> {
        self.account_id.as_deref().filter(|id| !id.is_empty())
    }

    /// A record with no usable account id is one this build cannot address, publish or
    /// remove. It is never dropped silently: a save carries it forward.
    fn unaddressed(&self) -> bool {
        self.account().is_none()
    }
}

/// One stored credential. Field names and encodings are Swift's `GoogleOAuthToken`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    #[serde(rename = "accessToken")]
    access: String,
    #[serde(
        rename = "refreshToken",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    refresh: String,
    #[serde(
        rename = "expiresAt",
        serialize_with = "serialize_expiry",
        deserialize_with = "deserialize_expiry"
    )]
    expires_at: i64,
    #[serde(default)]
    scope: String,
    /// Swift decodes this as a required field; this store never reads it back.
    #[serde(rename = "tokenType", default)]
    _token_type: String,
    #[serde(rename = "accountID", default)]
    account_id: Option<String>,
    #[serde(rename = "accountDisplayName", default)]
    display_name: Option<String>,
}

/// The collection item: Swift's `GoogleOAuthTokenCollection`.
///
/// `pending` is this store's own field. Swift decodes the collection with `JSONDecoder`,
/// which ignores keys it does not declare, so a Swift build reads this payload unchanged.
/// The field lists the legacy item names whose disposal is not finished: a delete that
/// failed, an item that could not be inspected, or a crash between the write and the
/// deletes. It makes cleanup retry durable across processes, where Swift's own
/// `pendingLegacyKeys` lives only in memory.
#[derive(Serialize, Deserialize)]
struct Stored {
    tokens: Vec<Record>,
    #[serde(
        rename = "pendingLegacyItems",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pending: Vec<String>,
}

/// The prior per-account index: Swift's `GoogleOAuthTokenIndex`.
#[derive(Deserialize)]
struct PriorIndex {
    #[serde(rename = "accountIDs")]
    account_ids: Vec<String>,
}

/// Validate the inventory and turn it into payload records.
///
/// A save that would file a credential under the wrong account, or under no account,
/// refuses instead of guessing.
fn to_records(tokens: &BTreeMap<String, super::Token>) -> Result<Vec<Record>, super::Error> {
    let mut records = Vec::with_capacity(tokens.len());
    for (account_id, token) in tokens {
        if account_id.is_empty() || token.account.id != account_id.as_str() {
            return Err(super::Error::Storage);
        }
        records.push(Record {
            access: token.access.clone(),
            refresh: token.refresh.clone(),
            expires_at: token.expires_at,
            scope: token.scope.clone(),
            _token_type: BEARER.to_string(),
            account_id: Some(account_id.clone()),
            display_name: Some(token.account.display_name.clone()),
        });
    }
    Ok(records)
}

/// Rebuild the inventory from payload records.
///
/// A record with no account cannot be addressed or bound, so it is not published. Two
/// records for one account are ambiguous and refuse the whole payload.
fn tokens_from(records: Vec<Record>) -> Result<BTreeMap<String, super::Token>, super::Error> {
    let mut tokens = BTreeMap::new();
    for record in records {
        let Some(account_id) = record.account().map(str::to_string) else {
            continue;
        };
        let token = super::Token {
            account: Account {
                id: account_id.clone(),
                display_name: record.display_name.unwrap_or_default(),
            },
            access: record.access,
            refresh: record.refresh,
            expires_at: record.expires_at,
            scope: record.scope,
        };
        if tokens.insert(account_id, token).is_some() {
            return Err(super::Error::Storage);
        }
    }
    Ok(tokens)
}

/// The prior per-account item name: Swift `tokenKey(accountID:)`.
fn prior_account_item(account_id: &str) -> String {
    let digest = Sha256::digest(account_id.as_bytes());
    let prefix: String = digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{PRIOR_ACCOUNT_PREFIX}{prefix}")
}

fn decode<T: serde::de::DeserializeOwned>(payload: &[u8]) -> Result<T, super::Error> {
    serde_json::from_slice(payload).map_err(|_| super::Error::Storage)
}

/// Seconds since Swift's reference date, the shape Swift's `JSONEncoder` writes for `Date`.
fn reference_seconds(unix: i64) -> Result<f64, &'static str> {
    let reference = unix
        .checked_sub(REFERENCE_EPOCH)
        .ok_or("expiry outside the payload range")?;
    if reference.unsigned_abs() > EXACT_LIMIT as u64 {
        return Err("expiry outside the exact number range");
    }
    Ok(reference as f64)
}

fn unix_seconds(reference: f64) -> Result<i64, &'static str> {
    if !reference.is_finite() {
        return Err("expiry is not a finite number");
    }
    let rounded = reference.round();
    if rounded.abs() > EXACT_LIMIT as f64 {
        return Err("expiry outside the exact number range");
    }
    (rounded as i64)
        .checked_add(REFERENCE_EPOCH)
        .ok_or("expiry outside the payload range")
}

fn serialize_expiry<S: serde::Serializer>(unix: &i64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(reference_seconds(*unix).map_err(serde::ser::Error::custom)?)
}

fn deserialize_expiry<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    unix_seconds(f64::deserialize(deserializer)?).map_err(serde::de::Error::custom)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::google::{Error, Store, Token};

    /// The two read-only scopes of `AppIdentity.googleScopes`.
    const SCOPE: &str = "https://www.googleapis.com/auth/calendar.events.readonly https://www.googleapis.com/auth/calendar.calendarlist.readonly";
    /// A fixed expiry, 2023-11-14T22:13:20Z.
    const EXPIRY: i64 = 1_700_000_000;

    /// The in-memory bytes backend. Every test injects one; no test reaches the host.
    #[derive(Default)]
    struct FakeState {
        items: BTreeMap<(String, String), Vec<u8>>,
        read_fails: bool,
        /// Account names whose read fails while every other read succeeds.
        read_failures: BTreeSet<String>,
        write_fails: bool,
        delete_fails: bool,
        delete_failures: BTreeSet<String>,
        account_reads: usize,
        writes: usize,
    }

    #[derive(Clone, Default)]
    struct FakeBytes(Arc<Mutex<FakeState>>);

    impl FakeBytes {
        fn state(&self) -> MutexGuard<'_, FakeState> {
            self.0.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// Put a payload in this build's service, as an earlier layout would have.
        fn seed(&self, account: &str, payload: &str) {
            self.seed_in(SERVICE, account, payload);
        }

        fn seed_in(&self, service: &str, account: &str, payload: &str) {
            self.state().items.insert(
                (service.to_string(), account.to_string()),
                payload.as_bytes().to_vec(),
            );
        }

        fn payload(&self, account: &str) -> Option<Vec<u8>> {
            self.state()
                .items
                .get(&(SERVICE.to_string(), account.to_string()))
                .cloned()
        }

        fn text(&self, account: &str) -> Option<String> {
            self.payload(account)
                .map(|payload| String::from_utf8_lossy(&payload).into_owned())
        }

        /// Account names this build's service holds.
        fn accounts(&self) -> BTreeSet<String> {
            self.state()
                .items
                .keys()
                .filter(|(service, _)| service == SERVICE)
                .map(|(_, account)| account.clone())
                .collect()
        }

        /// Every service a write or seed touched.
        fn services(&self) -> BTreeSet<String> {
            self.state()
                .items
                .keys()
                .map(|(service, _)| service.clone())
                .collect()
        }

        /// Account names one service holds.
        fn items_in(&self, service: &str) -> BTreeSet<String> {
            self.state()
                .items
                .keys()
                .filter(|(held, _)| held == service)
                .map(|(_, account)| account.clone())
                .collect()
        }

        fn snapshot(&self) -> BTreeMap<(String, String), Vec<u8>> {
            self.state().items.clone()
        }

        fn fail_reads(&self) {
            self.state().read_fails = true;
        }

        /// Fail the read of one item only, so a cleanup can be inspected on its own.
        fn fail_read_of(&self, account: &str) {
            self.state().read_failures.insert(account.to_string());
        }

        fn fail_writes(&self) {
            self.state().write_fails = true;
        }

        fn fail_deletes(&self) {
            self.state().delete_fails = true;
        }

        /// Let a later operation retry what failed before.
        fn allow_reads(&self) {
            let mut state = self.state();
            state.read_fails = false;
            state.read_failures.clear();
        }

        fn allow_deletes(&self) {
            self.state().delete_fails = false;
        }

        /// Another writer removes one item, as a second instance would.
        fn remove(&self, account: &str) {
            self.state()
                .items
                .remove(&(SERVICE.to_string(), account.to_string()));
        }
    }

    impl Bytes for FakeBytes {
        fn read(&self, service: &str, account: &str) -> Result<Option<Vec<u8>>, Error> {
            let mut state = self.state();
            state.account_reads += usize::from(account.starts_with(PRIOR_ACCOUNT_PREFIX));
            if state.read_fails || state.read_failures.contains(account) {
                return Err(Error::Storage);
            }
            Ok(state
                .items
                .get(&(service.to_string(), account.to_string()))
                .cloned())
        }

        fn write(&self, service: &str, account: &str, payload: &[u8]) -> Result<(), Error> {
            let mut state = self.state();
            state.writes += 1;
            if state.write_fails {
                return Err(Error::Storage);
            }
            state
                .items
                .insert((service.to_string(), account.to_string()), payload.to_vec());
            Ok(())
        }

        fn delete(&self, service: &str, account: &str) -> Result<(), Error> {
            let mut state = self.state();
            if state.delete_fails || state.delete_failures.contains(account) {
                return Err(Error::Storage);
            }
            state
                .items
                .remove(&(service.to_string(), account.to_string()));
            Ok(())
        }
    }

    /// The store under test, with injected bytes and this build's service.
    fn store(fake: &FakeBytes) -> Keychain {
        Keychain {
            service: SERVICE.to_owned(),
            bytes: Box::new(fake.clone()),
        }
    }

    fn credential(account_id: &str, display_name: &str) -> Token {
        Token {
            account: Account {
                id: account_id.to_string(),
                display_name: display_name.to_string(),
            },
            access: format!("access-{account_id}"),
            refresh: format!("refresh-{account_id}"),
            expires_at: EXPIRY,
            scope: SCOPE.to_string(),
        }
    }

    fn inventory(tokens: &[Token]) -> BTreeMap<String, Token> {
        tokens
            .iter()
            .map(|token| (token.account.id.clone(), token.clone()))
            .collect()
    }

    /// `Token` has no `Debug`, so compare field by field.
    fn assert_same(got: &Token, want: &Token) {
        assert_eq!(got.account.id, want.account.id, "account id");
        assert_eq!(
            got.account.display_name, want.account.display_name,
            "display name"
        );
        assert_eq!(got.access, want.access, "access token");
        assert_eq!(got.refresh, want.refresh, "refresh token");
        assert_eq!(got.expires_at, want.expires_at, "expiry");
        assert_eq!(got.scope, want.scope, "scope");
    }

    /// `Token` has no `Debug`, so an error result is matched, not formatted.
    fn assert_storage_error<T>(result: Result<T, Error>) {
        match result {
            Ok(_) => panic!("expected a storage error"),
            Err(error) => assert_eq!(error, Error::Storage),
        }
    }

    /// Swift `GoogleOAuthClient.tokenKey(accountID:)`: the first 16 lowercase hex characters
    /// of the SHA-256 digest of the account id.
    fn prior_item(account_id: &str) -> String {
        let digest = Sha256::digest(account_id.as_bytes());
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("google.oauth.token.{}", &hex[..16])
    }

    /// A Swift-shaped collection payload.
    fn collection_payload(tokens: Value) -> String {
        json!({ "tokens": tokens }).to_string()
    }

    /// A Swift-shaped single token payload.
    fn token_payload(account_id: &str, display_name: &str) -> String {
        json!({
            "accessToken": format!("access-{account_id}"),
            "refreshToken": format!("refresh-{account_id}"),
            "expiresAt": EXPIRY - REFERENCE_EPOCH,
            "scope": SCOPE,
            "tokenType": "Bearer",
            "accountID": account_id,
            "accountDisplayName": display_name,
        })
        .to_string()
    }

    fn saved_collection(fake: &FakeBytes) -> Value {
        let text = fake.text(COLLECTION).expect("the collection item");
        serde_json::from_str(&text).expect("collection json")
    }

    /// A Swift-shaped record value, for building payloads field by field.
    fn record_value(account_id: &str, display_name: &str) -> Value {
        serde_json::from_str(&token_payload(account_id, display_name)).expect("record json")
    }

    /// A record Swift wrote for a token it never bound to an account: `accountID` absent.
    fn unaddressed_value(account_id: &str, display_name: &str) -> Value {
        let mut record = record_value(account_id, display_name);
        record.as_object_mut().expect("object").remove("accountID");
        record
    }

    /// The access token of every record the collection item holds.
    fn saved_access_tokens(fake: &FakeBytes) -> Vec<String> {
        saved_collection(fake)["tokens"]
            .as_array()
            .expect("records")
            .iter()
            .map(|record| {
                record["accessToken"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn an_empty_store_holds_no_credential() {
        let fake = FakeBytes::default();
        let tokens = store(&fake).load().expect("an empty inventory");
        assert!(tokens.is_empty());
        assert!(fake.accounts().is_empty());
    }

    #[test]
    fn a_round_trip_keeps_each_account_credential() {
        let fake = FakeBytes::default();
        let store = store(&fake);
        let alice = credential("alice@example.com", "Alice");
        let bob = credential("bob@example.com", "Bob");

        store
            .save(&inventory(&[alice.clone(), bob.clone()]))
            .expect("save");

        let tokens = store.load().expect("load");
        assert_eq!(tokens.len(), 2);
        assert_same(&tokens["alice@example.com"], &alice);
        assert_same(&tokens["bob@example.com"], &bob);
    }

    #[test]
    fn the_payload_keeps_the_swift_collection_shape() {
        let fake = FakeBytes::default();
        store(&fake)
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");

        let collection = saved_collection(&fake);
        let token = &collection["tokens"][0];
        assert_eq!(token["accessToken"], "access-alice@example.com");
        assert_eq!(token["refreshToken"], "refresh-alice@example.com");
        assert_eq!(
            token["expiresAt"],
            Value::from((EXPIRY - REFERENCE_EPOCH) as f64)
        );
        assert_eq!(token["scope"], SCOPE);
        assert_eq!(token["tokenType"], "Bearer");
        assert_eq!(token["accountID"], "alice@example.com");
        assert_eq!(token["accountDisplayName"], "Alice");
        assert_eq!(collection["tokens"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn the_collection_item_is_the_only_item_written() {
        let fake = FakeBytes::default();
        let store = store(&fake);

        store
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");
        store
            .save(&inventory(&[
                credential("alice@example.com", "Alice"),
                credential("bob@example.com", "Bob"),
            ]))
            .expect("save");

        assert_eq!(
            fake.accounts(),
            BTreeSet::from([COLLECTION.to_string()]),
            "one opaque collection item, no per-account item"
        );
    }

    #[test]
    fn a_cleared_inventory_writes_an_empty_collection() {
        let fake = FakeBytes::default();
        let store = store(&fake);
        store
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");

        store.save(&BTreeMap::new()).expect("clear");

        assert_eq!(fake.text(COLLECTION).as_deref(), Some(r#"{"tokens":[]}"#));
        assert!(store.load().expect("load").is_empty());
    }

    #[test]
    fn a_save_refuses_a_credential_filed_under_another_account() {
        let fake = FakeBytes::default();
        let store = store(&fake);
        store
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");
        let before = fake.snapshot();

        let mut misfiled = credential("bob@example.com", "Bob");
        misfiled.account.id = "someone-else@example.com".to_string();
        let mut tokens = BTreeMap::new();
        tokens.insert("bob@example.com".to_string(), misfiled);

        assert_eq!(store.save(&tokens), Err(Error::Storage));
        assert_eq!(fake.snapshot(), before, "the previous inventory survives");
    }

    #[test]
    fn a_save_refuses_an_empty_account_id() {
        let fake = FakeBytes::default();
        let store = store(&fake);
        let mut tokens = BTreeMap::new();
        tokens.insert(String::new(), credential("", "Nobody"));

        assert_eq!(store.save(&tokens), Err(Error::Storage));
        assert_eq!(fake.snapshot(), BTreeMap::new(), "nothing was written");
    }

    #[test]
    fn a_save_refuses_an_expiry_the_payload_cannot_represent() {
        let fake = FakeBytes::default();
        let store = store(&fake);
        store
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");
        let before = fake.snapshot();

        let mut extreme = credential("bob@example.com", "Bob");
        extreme.expires_at = i64::MAX;

        assert_eq!(
            store.save(&inventory(&[extreme])),
            Err(Error::Storage),
            "a silently truncated expiry is a wrong reconnect time"
        );
        assert_eq!(fake.snapshot(), before);
    }

    #[test]
    fn a_failed_write_keeps_the_previous_inventory() {
        let fake = FakeBytes::default();
        let store = store(&fake);
        let alice = credential("alice@example.com", "Alice");
        store
            .save(&inventory(std::slice::from_ref(&alice)))
            .expect("save");
        fake.fail_writes();

        assert_eq!(
            store.save(&inventory(&[credential("bob@example.com", "Bob")])),
            Err(Error::Storage)
        );

        let tokens = store.load().expect("load");
        assert_eq!(tokens.len(), 1);
        assert_same(&tokens["alice@example.com"], &alice);
    }

    #[test]
    fn a_failed_read_is_a_storage_error() {
        let fake = FakeBytes::default();
        let store = store(&fake);
        store
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");
        fake.fail_reads();

        assert_storage_error(store.load());
    }

    #[test]
    fn a_corrupt_collection_is_refused_and_left_untouched() {
        let fake = FakeBytes::default();
        fake.seed(COLLECTION, "{not json");
        let before = fake.snapshot();

        assert_storage_error(store(&fake).load());
        assert_eq!(
            fake.snapshot(),
            before,
            "invalid data cannot trigger cleanup"
        );
    }

    #[test]
    fn a_corrupt_prior_index_is_refused_and_left_untouched() {
        let fake = FakeBytes::default();
        fake.seed(PRIOR_INDEX, "{}");
        let before = fake.snapshot();

        assert_storage_error(store(&fake).load());
        assert_eq!(
            fake.snapshot(),
            before,
            "invalid data cannot trigger cleanup"
        );
    }

    #[test]
    fn a_corrupt_prior_single_token_is_refused_and_left_untouched() {
        let fake = FakeBytes::default();
        fake.seed(PRIOR_SINGLE, "[]");
        let before = fake.snapshot();

        assert_storage_error(store(&fake).load());
        assert_eq!(
            fake.snapshot(),
            before,
            "invalid data cannot trigger cleanup"
        );
    }

    #[test]
    fn a_collection_with_two_credentials_for_one_account_is_refused() {
        let fake = FakeBytes::default();
        let record: Value = serde_json::from_str(&token_payload("alice@example.com", "Alice"))
            .expect("record json");
        fake.seed(COLLECTION, &collection_payload(json!([record, record])));

        assert_storage_error(store(&fake).load());
    }

    #[test]
    fn an_unassigned_credential_is_not_published() {
        let fake = FakeBytes::default();
        let mut unassigned: Value =
            serde_json::from_str(&token_payload("alice@example.com", "Alice"))
                .expect("record json");
        unassigned["accountID"] = Value::Null;
        let assigned: Value =
            serde_json::from_str(&token_payload("bob@example.com", "Bob")).expect("record json");
        fake.seed(
            COLLECTION,
            &collection_payload(json!([unassigned, assigned])),
        );

        let tokens = store(&fake).load().expect("load");
        assert_eq!(
            tokens.keys().cloned().collect::<Vec<_>>(),
            vec!["bob@example.com".to_string()]
        );
    }

    #[test]
    fn an_unassigned_single_token_is_not_published() {
        let fake = FakeBytes::default();
        let mut payload: Value = serde_json::from_str(&token_payload("alice@example.com", "Alice"))
            .expect("record json");
        payload.as_object_mut().expect("object").remove("accountID");
        fake.seed(PRIOR_SINGLE, &payload.to_string());

        let tokens = store(&fake).load().expect("load");
        assert!(tokens.is_empty(), "no account to attach it to");
    }

    #[test]
    fn a_save_keeps_a_credential_the_collection_cannot_address() {
        let fake = FakeBytes::default();
        fake.seed(
            COLLECTION,
            &collection_payload(json!([
                record_value("alice@example.com", "Alice"),
                unaddressed_value("carol@example.com", "Carol"),
            ])),
        );
        let store = store(&fake);

        let tokens = store.load().expect("load");
        assert_eq!(
            tokens.keys().cloned().collect::<Vec<_>>(),
            vec!["alice@example.com".to_string()],
            "no account to publish it under"
        );

        store.save(&tokens).expect("save");

        assert_eq!(
            saved_access_tokens(&fake),
            vec![
                "access-alice@example.com".to_string(),
                "access-carol@example.com".to_string(),
            ],
            "the credential this build cannot address survives the save"
        );
    }

    #[test]
    fn a_save_carries_the_oldest_unaddressable_credential_into_the_collection() {
        let fake = FakeBytes::default();
        fake.seed(
            PRIOR_SINGLE,
            &unaddressed_value("carol@example.com", "Carol").to_string(),
        );
        let store = store(&fake);
        assert!(
            store.load().expect("load").is_empty(),
            "no account to attach it to"
        );

        store
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");

        assert!(
            saved_access_tokens(&fake).contains(&"access-carol@example.com".to_string()),
            "the prior credential is carried forward before its item is removed"
        );
        assert!(
            !fake.accounts().contains(PRIOR_SINGLE),
            "the superseded item is still cleaned up"
        );
    }

    #[test]
    fn a_save_refuses_to_replace_a_collection_it_cannot_read() {
        let fake = FakeBytes::default();
        store(&fake)
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");
        let before = fake.snapshot();
        fake.fail_read_of(COLLECTION);

        assert_eq!(
            store(&fake).save(&inventory(&[credential("bob@example.com", "Bob")])),
            Err(Error::Storage),
            "an unread payload may hold a credential this build cannot address"
        );
        assert_eq!(fake.snapshot(), before, "nothing was written or deleted");
    }

    #[test]
    fn a_save_refuses_to_replace_a_collection_it_cannot_decode() {
        let fake = FakeBytes::default();
        fake.seed(COLLECTION, "{not json");
        let before = fake.snapshot();

        assert_eq!(
            store(&fake).save(&inventory(&[credential("alice@example.com", "Alice")])),
            Err(Error::Storage)
        );
        assert_eq!(fake.snapshot(), before, "nothing was written or deleted");
    }

    #[test]
    fn a_credential_without_a_refresh_token_reads_as_empty() {
        let fake = FakeBytes::default();
        let mut payload: Value = serde_json::from_str(&token_payload("alice@example.com", "Alice"))
            .expect("record json");
        payload
            .as_object_mut()
            .expect("object")
            .remove("refreshToken");
        fake.seed(COLLECTION, &collection_payload(json!([payload])));

        let tokens = store(&fake).load().expect("load");
        assert_eq!(tokens["alice@example.com"].refresh, "");
    }

    #[test]
    fn a_credential_without_a_display_name_reads_as_unnamed() {
        let fake = FakeBytes::default();
        let mut payload: Value = serde_json::from_str(&token_payload("alice@example.com", "Alice"))
            .expect("record json");
        payload
            .as_object_mut()
            .expect("object")
            .remove("accountDisplayName");
        fake.seed(COLLECTION, &collection_payload(json!([payload])));

        let tokens = store(&fake).load().expect("load");
        assert_eq!(tokens["alice@example.com"].account.display_name, "");
    }

    #[test]
    fn a_prior_single_token_payload_is_recovered() {
        let fake = FakeBytes::default();
        fake.seed(PRIOR_SINGLE, &token_payload("alice@example.com", "Alice"));

        let tokens = store(&fake).load().expect("load");
        assert_same(
            &tokens["alice@example.com"],
            &credential("alice@example.com", "Alice"),
        );
    }

    #[test]
    fn a_prior_account_index_layout_is_recovered() {
        let fake = FakeBytes::default();
        fake.seed(
            PRIOR_INDEX,
            &json!({ "accountIDs": ["alice@example.com", "bob@example.com"] }).to_string(),
        );
        fake.seed(
            &prior_item("alice@example.com"),
            &token_payload("alice@example.com", "Alice"),
        );
        fake.seed(
            &prior_item("bob@example.com"),
            &token_payload("bob@example.com", "Bob"),
        );

        let tokens = store(&fake).load().expect("load");
        assert_eq!(tokens.len(), 2);
        assert_same(
            &tokens["alice@example.com"],
            &credential("alice@example.com", "Alice"),
        );
        assert_same(
            &tokens["bob@example.com"],
            &credential("bob@example.com", "Bob"),
        );
    }

    #[test]
    fn a_prior_item_filed_under_another_account_is_refused() {
        let fake = FakeBytes::default();
        fake.seed(
            PRIOR_INDEX,
            &json!({ "accountIDs": ["alice@example.com"] }).to_string(),
        );
        fake.seed(
            &prior_item("alice@example.com"),
            &token_payload("bob@example.com", "Bob"),
        );

        assert_storage_error(store(&fake).load());
    }

    #[test]
    fn a_prior_index_entry_without_its_item_is_refused() {
        let fake = FakeBytes::default();
        fake.seed(
            PRIOR_INDEX,
            &json!({ "accountIDs": ["alice@example.com"] }).to_string(),
        );

        assert_storage_error(store(&fake).load());
    }

    #[test]
    fn a_prior_index_with_an_empty_account_id_is_refused() {
        let fake = FakeBytes::default();
        fake.seed(PRIOR_INDEX, &json!({ "accountIDs": [""] }).to_string());

        assert_storage_error(store(&fake).load());
    }

    #[test]
    fn an_empty_prior_index_falls_through_to_the_single_token() {
        let fake = FakeBytes::default();
        fake.seed(PRIOR_INDEX, &json!({ "accountIDs": [] }).to_string());
        fake.seed(PRIOR_SINGLE, &token_payload("alice@example.com", "Alice"));

        let tokens = store(&fake).load().expect("load");
        assert_same(
            &tokens["alice@example.com"],
            &credential("alice@example.com", "Alice"),
        );
    }

    #[test]
    fn the_collection_wins_over_a_stale_prior_layout() {
        let fake = FakeBytes::default();
        fake.seed(
            COLLECTION,
            &collection_payload(
                serde_json::from_str::<Value>(&token_payload("alice@example.com", "Alice"))
                    .map(|record| json!([record]))
                    .expect("record json"),
            ),
        );
        fake.seed(PRIOR_SINGLE, &token_payload("bob@example.com", "Bob"));
        let before = fake.snapshot();

        let tokens = store(&fake).load().expect("load");
        assert_eq!(
            tokens.keys().cloned().collect::<Vec<_>>(),
            vec!["alice@example.com".to_string()]
        );
        assert_eq!(fake.snapshot(), before, "no pending plan means no cleanup");
    }

    #[test]
    fn a_save_removes_the_prior_layout() {
        let fake = FakeBytes::default();
        fake.seed(
            PRIOR_INDEX,
            &json!({ "accountIDs": ["alice@example.com"] }).to_string(),
        );
        fake.seed(
            &prior_item("alice@example.com"),
            &token_payload("alice@example.com", "Alice"),
        );
        fake.seed(PRIOR_SINGLE, &token_payload("alice@example.com", "Alice"));

        store(&fake)
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");

        assert_eq!(
            fake.accounts(),
            BTreeSet::from([COLLECTION.to_string()]),
            "prior items are gone"
        );
    }

    #[test]
    fn a_removed_account_leaves_no_item_behind() {
        let fake = FakeBytes::default();
        let store = store(&fake);
        store
            .save(&inventory(&[
                credential("alice@example.com", "Alice"),
                credential("bob@example.com", "Bob"),
            ]))
            .expect("save");

        store
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("remove bob");

        let tokens = store.load().expect("load");
        assert_eq!(
            tokens.keys().cloned().collect::<Vec<_>>(),
            vec!["alice@example.com".to_string()]
        );
        let text = fake.text(COLLECTION).expect("collection item");
        assert!(!text.contains("bob@example.com"), "no credential for bob");
    }

    #[test]
    fn a_failed_prior_cleanup_does_not_fail_the_save() {
        let fake = FakeBytes::default();
        fake.seed(PRIOR_SINGLE, &token_payload("bob@example.com", "Bob"));
        fake.fail_deletes();
        let store = store(&fake);
        let inventory = inventory(&[credential("alice@example.com", "Alice")]);

        store
            .save(&inventory)
            .expect("the collection write is the save");
        assert!(
            fake.accounts().contains(PRIOR_SINGLE),
            "the failed delete leaves its item for a retry"
        );

        let tokens = store.load().expect("load");
        assert_eq!(
            tokens.keys().cloned().collect::<Vec<_>>(),
            vec!["alice@example.com".to_string()],
            "the collection wins over the leftover"
        );

        fake.allow_deletes();
        store
            .save(&inventory)
            .expect("the retry is part of the next save");
        assert_eq!(
            fake.accounts(),
            BTreeSet::from([COLLECTION.to_string()]),
            "the retry removes the leftover"
        );
    }

    #[test]
    fn a_prior_index_that_cannot_be_read_is_kept_for_a_later_save() {
        let fake = FakeBytes::default();
        fake.seed(
            PRIOR_INDEX,
            &json!({ "accountIDs": ["bob@example.com"] }).to_string(),
        );
        fake.seed(
            &prior_item("bob@example.com"),
            &token_payload("bob@example.com", "Bob"),
        );
        fake.fail_read_of(PRIOR_INDEX);
        let store = store(&fake);
        let inventory = inventory(&[credential("alice@example.com", "Alice")]);

        store.save(&inventory).expect("save");
        assert!(
            fake.accounts().contains(PRIOR_INDEX),
            "an index this build cannot read is the only record of the items it names"
        );
        assert!(
            fake.accounts().contains(&prior_item("bob@example.com")),
            "the item it names stays with it"
        );

        fake.allow_reads();
        store.save(&inventory).expect("retry");
        assert_eq!(
            fake.accounts(),
            BTreeSet::from([COLLECTION.to_string()]),
            "the retry cleans up once the index is readable"
        );
    }

    #[test]
    fn a_prior_index_that_cannot_be_decoded_is_kept() {
        let fake = FakeBytes::default();
        fake.seed(PRIOR_INDEX, "{}");
        let store = store(&fake);
        let inventory = inventory(&[credential("alice@example.com", "Alice")]);

        store.save(&inventory).expect("save");
        store.save(&inventory).expect("a later save");

        assert!(
            fake.accounts().contains(PRIOR_INDEX),
            "the bytes may still name credentials this build cannot enumerate"
        );
    }

    #[test]
    fn a_prior_single_token_that_cannot_be_read_is_kept_for_a_later_save() {
        let fake = FakeBytes::default();
        fake.seed(PRIOR_SINGLE, &token_payload("bob@example.com", "Bob"));
        fake.fail_read_of(PRIOR_SINGLE);
        let store = store(&fake);
        let inventory = inventory(&[credential("alice@example.com", "Alice")]);

        store.save(&inventory).expect("save");
        assert!(
            fake.accounts().contains(PRIOR_SINGLE),
            "deleting an unread record destroys what it holds"
        );

        fake.allow_reads();
        store.save(&inventory).expect("retry");
        assert!(
            !fake.accounts().contains(PRIOR_SINGLE),
            "the retry removes it"
        );
    }

    #[test]
    fn an_undecodable_prior_single_token_is_kept() {
        let fake = FakeBytes::default();
        fake.seed(PRIOR_SINGLE, "[]");

        store(&fake)
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");

        assert!(
            fake.accounts().contains(PRIOR_SINGLE),
            "this build decodes a narrower shape than Swift wrote, so the bytes may still be a credential"
        );
    }

    #[test]
    fn no_save_destroys_a_credential_this_build_cannot_address() {
        let mut empty_account = unaddressed_value("carol@example.com", "Carol");
        empty_account["accountID"] = json!("");
        let cases = [
            (
                "a collection record without an account",
                COLLECTION,
                collection_payload(json!([
                    record_value("alice@example.com", "Alice"),
                    unaddressed_value("carol@example.com", "Carol"),
                ])),
            ),
            (
                "a collection record with an empty account",
                COLLECTION,
                collection_payload(json!([empty_account])),
            ),
            (
                "the oldest single item",
                PRIOR_SINGLE,
                unaddressed_value("carol@example.com", "Carol").to_string(),
            ),
        ];

        for (label, item, payload) in cases {
            let fake = FakeBytes::default();
            fake.seed(item, &payload);
            let store = store(&fake);
            let first = store.load().expect("load");
            store.save(&first).expect("save");
            let second = store.load().expect("reload");
            store.save(&second).expect("second save");

            assert_eq!(
                saved_access_tokens(&fake)
                    .iter()
                    .filter(|access| access.as_str() == "access-carol@example.com")
                    .count(),
                1,
                "{label}: kept exactly once"
            );
        }
    }

    #[test]
    fn no_cleanup_deletes_a_prior_item_it_could_not_inspect() {
        let cases = [
            (
                "an unreadable index",
                PRIOR_INDEX,
                json!({ "accountIDs": ["bob@example.com"] }).to_string(),
                Some(PRIOR_INDEX),
                true,
            ),
            (
                "an undecodable index",
                PRIOR_INDEX,
                "{}".to_string(),
                None,
                true,
            ),
            (
                "an unreadable single item",
                PRIOR_SINGLE,
                token_payload("bob@example.com", "Bob"),
                Some(PRIOR_SINGLE),
                true,
            ),
            (
                "an undecodable single item",
                PRIOR_SINGLE,
                "[]".to_string(),
                None,
                true,
            ),
        ];

        for (label, item, payload, failed_read, kept) in cases {
            let fake = FakeBytes::default();
            fake.seed(item, &payload);
            if let Some(failed) = failed_read {
                fake.fail_read_of(failed);
            }

            store(&fake)
                .save(&inventory(&[credential("alice@example.com", "Alice")]))
                .expect("save");

            assert_eq!(fake.accounts().contains(item), kept, "{label}: kept={kept}");
        }
    }

    #[test]
    fn a_cleanup_retries_an_item_the_index_no_longer_names() {
        let fake = FakeBytes::default();
        fake.seed(
            PRIOR_INDEX,
            &json!({ "accountIDs": ["bob@example.com"] }).to_string(),
        );
        fake.seed(
            &prior_item("bob@example.com"),
            &token_payload("bob@example.com", "Bob"),
        );
        fake.fail_deletes();
        let store = store(&fake);
        let inventory = inventory(&[credential("alice@example.com", "Alice")]);
        store.save(&inventory).expect("save");

        // Another instance removes the index between attempts.
        fake.remove(PRIOR_INDEX);
        fake.allow_deletes();
        store.save(&inventory).expect("retry");

        assert!(
            !fake.accounts().contains(&prior_item("bob@example.com")),
            "the retry remembers the item the index no longer names"
        );
    }

    #[test]
    fn a_failed_cleanup_records_its_plan_in_the_collection() {
        let fake = FakeBytes::default();
        fake.seed(
            PRIOR_INDEX,
            &json!({ "accountIDs": ["bob@example.com"] }).to_string(),
        );
        fake.seed(
            &prior_item("bob@example.com"),
            &token_payload("bob@example.com", "Bob"),
        );
        fake.fail_deletes();
        let store = store(&fake);
        let inventory = inventory(&[credential("alice@example.com", "Alice")]);

        store.save(&inventory).expect("save");
        let plan: Vec<String> = saved_collection(&fake)["pendingLegacyItems"]
            .as_array()
            .expect("the plan travels with the collection")
            .iter()
            .map(|name| name.as_str().unwrap_or_default().to_string())
            .collect();
        assert!(plan.contains(&prior_item("bob@example.com")));
        assert!(plan.contains(&PRIOR_INDEX.to_string()));

        fake.allow_deletes();
        store.save(&inventory).expect("retry");
        assert!(
            saved_collection(&fake).get("pendingLegacyItems").is_none(),
            "the plan is cleared only when nothing is owed"
        );
    }

    // A restart followed by save masked missing load-time cleanup. Clearing all
    // faults together also hid starvation behind a permanently failing prefix.
    // Rebuild the store on every pass and keep individual faults active.
    #[test]
    fn recovery_after_last_removal_needs_no_later_save() {
        let fake = FakeBytes::default();
        fake.seed(PRIOR_SINGLE, &token_payload("old", "Old"));
        fake.fail_deletes();
        store(&fake).save(&BTreeMap::new()).unwrap();
        fake.allow_deletes();
        assert!(store(&fake).load().unwrap().is_empty());
        assert!(fake.payload(PRIOR_SINGLE).is_none());
        assert!(saved_collection(&fake).get("pendingLegacyItems").is_none());
        let writes = fake.state().writes;
        assert!(store(&fake).load().unwrap().is_empty());
        assert_eq!(fake.state().writes, writes);
    }

    fn queued(fake: &FakeBytes, count: usize) -> Vec<String> {
        let mut names = Vec::new();
        for i in 0..count {
            let id = format!("fixture-{i}");
            let name = prior_item(&id);
            fake.seed(&name, &token_payload(&id, "Fixture"));
            names.push(name);
        }
        names.sort();
        fake.seed(
            COLLECTION,
            &json!({"tokens":[], "pendingLegacyItems":names}).to_string(),
        );
        names
    }

    #[test]
    fn recovery_preserves_live_unresolved_and_misfiled_records() {
        let fake = FakeBytes::default();
        let names = queued(&fake, 3);
        let mut payload = saved_collection(&fake);
        payload["tokens"] = json!([
            record_value("live", "Live"),
            unaddressed_value("old", "Old")
        ]);
        payload["tokens"][0]["futureField"] = json!(42);
        payload["futureMetadata"] = json!("preserve");
        fake.seed(COLLECTION, &payload.to_string());
        fake.seed(&names[0], &token_payload("different", "Different"));
        fake.seed(
            &names[1],
            &unaddressed_value("unknown", "Unknown").to_string(),
        );
        fake.seed(PRIOR_SINGLE, &token_payload("unlisted", "Unlisted"));
        assert!(store(&fake).load().unwrap().contains_key("live"));
        assert!(fake.payload(&names[0]).is_some(), "misfiled item");
        assert!(fake.payload(&names[1]).is_some(), "unresolved item");
        assert!(fake.payload(PRIOR_SINGLE).is_some(), "unlisted item");
        assert!(fake.payload(&names[2]).is_none());
        let after = saved_collection(&fake);
        assert_eq!(after["tokens"], payload["tokens"]);
        assert_eq!(after["futureMetadata"], payload["futureMetadata"]);
    }

    #[test]
    fn ambiguous_inventory_cannot_trigger_cleanup() {
        let fake = FakeBytes::default();
        queued(&fake, 2);
        let mut payload = saved_collection(&fake);
        payload["tokens"] = json!([record_value("same", "One"), record_value("same", "Two")]);
        fake.seed(COLLECTION, &payload.to_string());
        let before = fake.snapshot();
        assert!(store(&fake).load().is_err());
        assert_eq!(fake.snapshot(), before);
        assert_eq!(fake.state().writes, 0);
    }

    #[test]
    fn recovery_rotates_past_permanent_read_failures() {
        fair_retries(true);
    }

    #[test]
    fn saves_rotate_past_permanent_read_failures() {
        fair_retries(false);
    }

    fn fair_retries(load_only: bool) {
        let fake = FakeBytes::default();
        let names = queued(&fake, MAX_PENDING * 2 + 1);
        for name in &names[..MAX_PENDING] {
            fake.fail_read_of(name);
        }
        for _ in 0..4 {
            fake.state().account_reads = 0;
            if load_only {
                assert!(store(&fake).load().unwrap().is_empty());
            } else {
                store(&fake).save(&BTreeMap::new()).unwrap();
            }
            assert!(fake.state().account_reads <= MAX_PENDING);
        }
        assert!(
            names[MAX_PENDING..]
                .iter()
                .all(|n| fake.payload(n).is_none())
        );
        assert!(
            names[..MAX_PENDING]
                .iter()
                .all(|n| fake.payload(n).is_some())
        );
    }

    #[test]
    fn mixed_cleanup_failures_do_not_block_other_deletes() {
        for recover in [false, true] {
            let fake = FakeBytes::default();
            let names = queued(&fake, 4);
            fake.state().delete_failures.insert(names[0].clone());
            fake.fail_read_of(&names[1]);
            if recover {
                store(&fake).load().unwrap();
            } else {
                store(&fake).save(&BTreeMap::new()).unwrap();
            }
            assert!(names[2..].iter().all(|n| fake.payload(n).is_none()));
            assert!(names[..2].iter().all(|n| fake.payload(n).is_some()));
            fake.state().delete_failures.clear();
            fake.allow_reads();
            store(&fake).load().unwrap();
            assert_eq!(fake.accounts(), BTreeSet::from([COLLECTION.to_owned()]));
        }
    }

    #[test]
    fn pending_items_beyond_one_retry_batch_survive_relaunch() {
        let fake = FakeBytes::default();
        let ids: Vec<_> = (0..=MAX_PENDING).map(|i| format!("fixture-{i}")).collect();
        fake.seed(PRIOR_INDEX, &json!({"accountIDs": ids}).to_string());
        for id in &ids {
            fake.seed(&prior_item(id), &token_payload(id, "Fixture"));
        }
        fake.fail_deletes();
        store(&fake).save(&BTreeMap::new()).unwrap();
        fake.remove(PRIOR_INDEX);
        fake.allow_deletes();
        for _ in 0..2 {
            store(&fake).save(&BTreeMap::new()).unwrap();
        }
        assert_eq!(fake.accounts().len(), 1);
        assert!(fake.accounts().contains(COLLECTION));
    }

    #[test]
    fn a_failed_cleanup_is_retried_by_a_new_store_after_the_index_is_gone() {
        let fake = FakeBytes::default();
        fake.seed(
            PRIOR_INDEX,
            &json!({ "accountIDs": ["bob@example.com"] }).to_string(),
        );
        fake.seed(
            &prior_item("bob@example.com"),
            &token_payload("bob@example.com", "Bob"),
        );
        fake.fail_deletes();
        let inventory = inventory(&[credential("alice@example.com", "Alice")]);

        store(&fake).save(&inventory).expect("save");

        // The process exits, and the index disappears before the next launch.
        fake.remove(PRIOR_INDEX);
        fake.allow_deletes();
        store(&fake).save(&inventory).expect("retry in a new store");

        assert!(
            !fake.accounts().contains(&prior_item("bob@example.com")),
            "the cleanup plan outlives the process that made it"
        );
    }

    #[test]
    fn a_failed_single_cleanup_does_not_duplicate_its_credential() {
        let fake = FakeBytes::default();
        fake.seed(
            PRIOR_SINGLE,
            &unaddressed_value("carol@example.com", "Carol").to_string(),
        );
        fake.fail_deletes();
        let inventory = inventory(&[credential("alice@example.com", "Alice")]);
        let store = store(&fake);

        store.save(&inventory).expect("save");
        store
            .save(&inventory)
            .expect("retry while the delete still fails");

        assert_eq!(
            saved_access_tokens(&fake)
                .iter()
                .filter(|access| access.as_str() == "access-carol@example.com")
                .count(),
            1,
            "a carried credential is recorded once, however often it is carried"
        );

        fake.allow_deletes();
        store.save(&inventory).expect("cleanup");
        assert!(!fake.accounts().contains(PRIOR_SINGLE));
        assert_eq!(
            saved_access_tokens(&fake)
                .iter()
                .filter(|access| access.as_str() == "access-carol@example.com")
                .count(),
            1
        );
    }

    #[test]
    fn a_malformed_legacy_hashed_item_is_kept_with_its_index() {
        let fake = FakeBytes::default();
        fake.seed(
            PRIOR_INDEX,
            &json!({ "accountIDs": ["bob@example.com"] }).to_string(),
        );
        fake.seed(&prior_item("bob@example.com"), "{not json");

        store(&fake)
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");

        assert!(
            fake.accounts().contains(&prior_item("bob@example.com")),
            "an item this build cannot decode is not a delete candidate"
        );
        assert!(
            fake.accounts().contains(PRIOR_INDEX),
            "the index that names it stays as long as the item does"
        );
    }

    #[test]
    fn an_unreadable_legacy_hashed_item_is_kept_with_its_index() {
        let fake = FakeBytes::default();
        fake.seed(
            PRIOR_INDEX,
            &json!({ "accountIDs": ["bob@example.com"] }).to_string(),
        );
        fake.seed(
            &prior_item("bob@example.com"),
            &token_payload("bob@example.com", "Bob"),
        );
        fake.fail_read_of(&prior_item("bob@example.com"));

        store(&fake)
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");

        assert!(
            fake.accounts().contains(&prior_item("bob@example.com")),
            "deleting a record this build could not read destroys it unseen"
        );
        assert!(fake.accounts().contains(PRIOR_INDEX));
    }

    #[test]
    fn a_legacy_hashed_item_without_an_account_is_carried_into_the_collection() {
        let fake = FakeBytes::default();
        fake.seed(
            COLLECTION,
            &collection_payload(json!([record_value("alice@example.com", "Alice")])),
        );
        fake.seed(
            PRIOR_INDEX,
            &json!({ "accountIDs": ["bob@example.com"] }).to_string(),
        );
        fake.seed(
            &prior_item("bob@example.com"),
            &unaddressed_value("carol@example.com", "Carol").to_string(),
        );

        store(&fake)
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");

        assert!(
            saved_access_tokens(&fake).contains(&"access-carol@example.com".to_string()),
            "a stale item may hold the only copy of a credential with no account"
        );
        assert!(!fake.accounts().contains(&prior_item("bob@example.com")));
    }

    #[test]
    fn a_stored_cleanup_plan_is_restricted_to_the_legacy_layout() {
        let fake = FakeBytes::default();
        let mut payload: Value = serde_json::from_str(&collection_payload(json!([record_value(
            "alice@example.com",
            "Alice"
        )])))
        .expect("collection json");
        payload["pendingLegacyItems"] = json!([
            "someone.elses.item",
            "google.oauth.tokens",
            "google.oauth.token.NOTHEX",
            "google.oauth.token.0123456789ABCDEF",
            prior_item("bob@example.com"),
        ]);
        fake.seed(COLLECTION, &payload.to_string());
        fake.seed("someone.elses.item", "not ours");
        fake.seed(
            &prior_item("bob@example.com"),
            &token_payload("bob@example.com", "Bob"),
        );

        let store = store(&fake);
        store
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");

        assert!(
            fake.accounts().contains("someone.elses.item"),
            "a stored plan never names an item outside the legacy layout"
        );
        assert!(
            !fake.accounts().contains(&prior_item("bob@example.com")),
            "a well-formed legacy name matching its record is honoured"
        );
        assert!(
            store.load().is_ok(),
            "the collection stays readable after the plan runs"
        );
    }

    #[test]
    fn an_odd_account_id_and_display_name_survive_the_round_trip() {
        let fake = FakeBytes::default();
        let store = store(&fake);
        let odd = Token {
            account: Account {
                id: "a\"quote\\slash\nnewline@example.com".to_string(),
                display_name: "Zoë 📅 \"Calendar\"\nsecond line".to_string(),
            },
            access: "access".to_string(),
            refresh: "refresh".to_string(),
            expires_at: EXPIRY,
            scope: SCOPE.to_string(),
        };
        let long = credential(&"x".repeat(300), "Long");

        store
            .save(&inventory(&[odd.clone(), long.clone()]))
            .expect("save");

        let tokens = store.load().expect("load");
        assert_same(&tokens[&odd.account.id], &odd);
        assert_same(&tokens[&long.account.id], &long);
    }

    #[test]
    fn expiry_seconds_survive_the_reference_date_round_trip() {
        for expiry in [0_i64, 1, -1, EXPIRY, 4_102_444_800, REFERENCE_EPOCH] {
            let fake = FakeBytes::default();
            let store = store(&fake);
            let mut token = credential("alice@example.com", "Alice");
            token.expires_at = expiry;

            store.save(&inventory(&[token])).expect("save");
            let tokens = store.load().expect("load");
            assert_eq!(tokens["alice@example.com"].expires_at, expiry);
        }
    }

    #[test]
    fn every_key_stays_in_this_builds_scope() {
        assert_eq!(SERVICE, "com.skeptomenos.meetingshield.rune.keychain");
        assert_ne!(
            SERVICE, "com.skeptomenos.meetingshield.keychain",
            "never the installed Swift app's service"
        );

        let fake = FakeBytes::default();
        store(&fake)
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");

        assert_eq!(
            fake.services(),
            BTreeSet::from([SERVICE.to_string()]),
            "one service, this build's own"
        );
        for account in fake.accounts() {
            assert!(
                account.starts_with("google.oauth."),
                "unexpected account name {account}"
            );
        }
    }

    #[test]
    fn the_store_is_a_shared_trait_object() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Keychain>();

        let fake = FakeBytes::default();
        let store = store(&fake);
        let shared: &dyn Store = &store;
        assert!(shared.load().expect("load").is_empty());
    }

    /// One client's namespace, over the same injected bytes.
    fn namespaced(fake: &FakeBytes, service: &str) -> Keychain {
        Keychain {
            service: service.to_string(),
            bytes: Box::new(fake.clone()),
        }
    }

    #[test]
    fn the_original_store_keeps_this_builds_own_service() {
        assert_eq!(Keychain::new().service, SERVICE);
    }

    #[test]
    fn each_client_reads_and_writes_its_own_namespace() {
        let fake = FakeBytes::default();
        let alice = namespaced(&fake, &client_service("client-a"));
        let bob = namespaced(&fake, &client_service("client-b"));
        assert_ne!(alice.service, bob.service, "independent namespaces");
        assert_ne!(alice.service, SERVICE, "never the original store");

        alice
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");

        assert!(
            bob.load().expect("load").is_empty(),
            "another client cannot read it"
        );
        assert_eq!(
            fake.items_in(&bob.service),
            BTreeSet::new(),
            "nothing was written for the other client"
        );
    }

    #[test]
    fn a_client_namespace_never_reads_the_original_store() {
        let fake = FakeBytes::default();
        store(&fake)
            .save(&inventory(&[credential("alice@example.com", "Alice")]))
            .expect("save");

        assert!(
            namespaced(&fake, &client_service("client-a"))
                .load()
                .expect("load")
                .is_empty()
        );
        assert_eq!(
            fake.items_in(SERVICE),
            BTreeSet::from([COLLECTION.to_string()]),
            "the original store keeps its credentials"
        );
    }

    #[test]
    fn a_client_namespace_is_stable_and_hides_the_public_id() {
        let id = "1234567890-abcdefghijklmnop.apps.googleusercontent.com";
        let service = client_service(id);
        assert_eq!(service, client_service(id), "stable across restarts");
        assert_ne!(
            service,
            client_service("1234567891-abcdefghijklmnop.apps.googleusercontent.com"),
            "one namespace per client id"
        );
        assert!(
            service.starts_with("com.skeptomenos.meetingshield.rune.keychain.client."),
            "this build's own service, in its own branch of the name space"
        );
        assert_ne!(service, SERVICE, "never the original store");
        assert!(
            !service.contains("1234567890"),
            "the service name does not spell the public client id"
        );
    }
}

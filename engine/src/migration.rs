//! Read-only Swift migration. Keep the report alongside the scheduler: a record
//! without a verified target is retained for review, never replayed by guesswork.
use crate::calendar::NormalizedEvent;
use crate::display::{display, DisplayMetadata};
use crate::import::{self, ExactEvent, ExactReminder, ImportError, ImportedReminder};
use crate::material::swift_fingerprint;
use crate::scheduler::RestoredAction;
use crate::{Preferences, Scheduler};

pub struct Preview {
    pub scheduler: Scheduler,
    pub events: Vec<NormalizedEvent>,
    pub display: DisplayMetadata,
    pub actions: Vec<ActionReport>,
}

pub struct ActionReport {
    pub record: ImportedReminder,
    /// Swift reference seconds, before the whole-second compatibility conversion.
    pub original_start_reference: Option<f64>,
    pub outcome: Outcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Applied,
    Unscoped,
    Blocked,
    UnsupportedProvider,
    MissingOccurrence,
    AmbiguousOccurrence,
    Ineligible,
    Expired,
    ConflictingActions,
    NoAction,
    MaterialMismatch,
    EndMismatch,
}

/// Preserve whole-second IDs. Distinguish fractional recurrence origins in
/// both provider identity and the iCal copy key used by the scheduler.
pub(crate) fn scheduled_id(raw: &str, original: Option<f64>) -> String {
    if let Some(origin) = original.filter(|date| date.fract() != 0.0) {
        format!("{raw}\u{1f}swift-origin:{origin}")
    } else {
        raw.to_owned()
    }
}

pub(crate) fn schedule_event(event: &NormalizedEvent, original: Option<f64>) -> NormalizedEvent {
    let mut event = event.clone();
    event.id = scheduled_id(&event.id, original);
    if let Some(uid) = event.ical_uid.as_mut().filter(|uid| !uid.is_empty()) {
        *uid = scheduled_id(uid, original);
    }
    event
}

/// Decode both source payloads together so no action is matched on rounded time.
/// Reconcile the returned scheduler with `events` after a restart.
pub fn preview(
    cache: &[u8],
    reminders: &[u8],
    now: i64,
    preferences: &Preferences,
) -> Result<Preview, ImportError> {
    let sources = import::exact_cache(cache)?;
    let events: Vec<_> = sources
        .iter()
        .map(|source| schedule_event(&source.event, source.original))
        .collect();
    let mut scheduler = Scheduler::default();
    scheduler.reconcile_events(&events, now, preferences);
    let mut actions = Vec::new();
    for action in import::exact_reminders(reminders)? {
        let outcome = match verify(&action, &sources, now, preferences) {
            Ok((index, decision)) => {
                let target = Scheduler::meeting_for_event(&events[index]);
                if events
                    .iter()
                    .filter(|event| {
                        let other = Scheduler::meeting_for_event(event);
                        target.account == other.account
                            && target.calendar == other.calendar
                            && target.id == other.id
                    })
                    .count()
                    == 1
                {
                    scheduler.restore_scoped(&target, decision, &events[index]);
                    Outcome::Applied
                } else {
                    Outcome::AmbiguousOccurrence
                }
            }
            Err(reason) => reason,
        };
        actions.push(ActionReport {
            record: action.record,
            original_start_reference: action.original,
            outcome,
        });
    }
    Ok(Preview {
        scheduler,
        events,
        display: display(cache)?,
        actions,
    })
}

fn verify(
    action: &ExactReminder,
    sources: &[ExactEvent],
    now: i64,
    preferences: &Preferences,
) -> Result<(usize, RestoredAction), Outcome> {
    let record = &action.record;
    let key = &record.occurrence;
    let (Some(account), Some(calendar)) = (&key.account, &key.calendar) else {
        return Err(Outcome::Unscoped);
    };
    if account.is_empty() || calendar.is_empty() || key.event.is_empty() {
        return Err(Outcome::Unscoped);
    }
    if record.legacy_migration_blocked {
        return Err(Outcome::Blocked);
    }
    if key.provider != "google" {
        return Err(Outcome::UnsupportedProvider);
    }
    let mut matches = sources.iter().enumerate().filter(|(_, source)| {
        source.provider == key.provider
            && source.event.account == *account
            && source.event.calendar == *calendar
            && source.event.id == key.event
            && source.original == action.original
    });
    let (index, source) = matches.next().ok_or(Outcome::MissingOccurrence)?;
    if matches.next().is_some() {
        return Err(Outcome::AmbiguousOccurrence);
    }
    if source.event.end <= now {
        return Err(Outcome::Expired);
    }
    if !crate::rules::evaluate(&source.event, preferences).enabled {
        return Err(Outcome::Ineligible);
    }
    let fingerprint = || {
        swift_fingerprint(&source.event, source.start, source.end).ok_or(Outcome::MaterialMismatch)
    };
    let decision = match (
        record.muted_until_event_end,
        record.snoozed_until,
        &record.dismissed_fingerprint,
        &record.acknowledgement,
    ) {
        (true, None, None, None) => RestoredAction::Mute,
        (false, Some(until), None, None) if until > now => RestoredAction::Snooze(until),
        (false, Some(_), None, None) => return Err(Outcome::Expired),
        (false, None, Some(saved), None) => {
            if fingerprint()? != saved.0 {
                return Err(Outcome::MaterialMismatch);
            }
            RestoredAction::Dismiss
        }
        (false, None, None, Some(saved)) => {
            if action.acknowledgement_end != Some(source.end) {
                return Err(Outcome::EndMismatch);
            }
            if fingerprint()? != saved.fingerprint.0 {
                return Err(Outcome::MaterialMismatch);
            }
            RestoredAction::Acknowledge
        }
        (false, None, None, None) => return Err(Outcome::NoAction),
        _ => return Err(Outcome::ConflictingActions),
    };
    Ok((index, decision))
}

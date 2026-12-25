//! Reminder scheduling, snooze and dismissal state.
//!
//! Ported from the Swift oracle `Sources/Services/ReminderScheduler.swift` and
//! `Sources/Services/ReminderStateStore.swift`. Times are Unix seconds.
//!
//! [`Scheduler`] owns the durable reminder state, so it serializes: a dismissal
//! and a snooze survive a restart, while the computed reminder list is rebuilt
//! by [`Scheduler::reconcile`] from freshly fetched meetings.
//!
//! Deliberate differences from the Swift oracle, forced by [`crate::Meeting`]:
//!
//! - State and grouping are two different identities, as in Swift. Durable
//!   state is keyed by the source occurrence (`OccurrenceKey`: account,
//!   calendar, provider event id and recurrence origin), so two events that
//!   share an iCalendar UID still keep their own mute, snooze and dismissal.
//!   Copy grouping is Swift's `CopyIdentity`: the UID, the recurrence origin and
//!   the current times. Only a [`crate::calendar::NormalizedEvent`] can prove
//!   that identity, so [`Scheduler::reconcile_events`] records it on each
//!   reminder and an occurrence passed to [`Scheduler::reconcile`] is always raw:
//!   an id string never merges two accounts. Copies that carry the identity
//!   group across accounts, calendars and provider ids; a changed start or end
//!   keeps them separate.
//! - One occurrence carries one decision, not four independent fields, and the
//!   decision records the member's complete material context: room, RSVP, event
//!   type and every link, which [`Meeting`] drops. A decision taken from the
//!   alert surface therefore retires on those changes too, not only a record
//!   restored from Swift.
//! - Dismiss, snooze, join acknowledgement and mute follow the Swift state
//!   store, including the fingerprint and expiry rules that end each one. The
//!   fallback path reads a joined reminder through
//!   [`Scheduler::due_with_acknowledgements`].
//! - One occurrence carries one decision, not four independent fields. Swift
//!   resolves priority at read time, so a snooze stored under a later join or
//!   dismissal comes back to life when that decision is retired. Here a higher
//!   decision refuses a lower action instead, and the persisted JSON cannot
//!   hold two decisions at once.
//! - [`Scheduler::acknowledge`], [`Scheduler::mute`] and [`Scheduler::dismiss`]
//!   suppress the whole copy group they are given, which is what the Swift
//!   controller does when it loops over `reminder.members`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::links::MeetingLink;
use crate::Meeting;

/// A snooze never moves past this many seconds before the meeting start.
pub const DANGER_POINT_SECONDS: i64 = 10;

/// A tick gap longer than this counts as a wake from sleep.
pub const WAKE_GAP_SECONDS: i64 = 60;

/// The single decision that stops a reminder for one occurrence.
///
/// Swift keeps snooze, dismissal, acknowledgement and mute as independent
/// fields and resolves them by priority when it reads. That lets a lower
/// decision be stored while a higher one already holds; when the higher one is
/// retired (a retitle, or "alert again"), the stale lower decision fires at a
/// time the person chose for a meeting that was already settled. One value per
/// occurrence rules the combination out, in memory and in the persisted JSON.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case", deny_unknown_fields)]
enum Suppression {
    /// No decision: the reminder follows its lead time.
    #[default]
    None,
    /// Deferred to `until`, clamped to the danger point at reconcile time.
    Snoozed { until: i64 },
    /// The person joined; holds while the material fingerprint matches.
    Acknowledged { fingerprint: String },
    /// The person dismissed; holds while the material fingerprint matches.
    Dismissed { fingerprint: String },
    /// Silenced for the rest of the occurrence, whatever changes.
    Muted,
}

impl Suppression {
    fn is_acknowledged(&self, meeting: &Meeting) -> bool {
        matches!(self, Self::Acknowledged { fingerprint: stored } if *stored == fingerprint(meeting))
    }

    fn is_dismissed(&self, meeting: &Meeting) -> bool {
        matches!(self, Self::Dismissed { fingerprint: stored } if *stored == fingerprint(meeting))
    }

    fn is_muted(&self) -> bool {
        matches!(self, Self::Muted)
    }

    fn snooze_deadline(&self) -> Option<i64> {
        match self {
            Self::Snoozed { until } => Some(*until),
            _ => None,
        }
    }
}

/// A decision restored from another store for exactly one occurrence.
///
/// The caller matches the record's material fingerprint to a meeting and
/// resolves precedence across records before calling
/// [`Scheduler::restore_scoped`]. The variant carries no fingerprint because the
/// engine records its own: a foreign digest cannot be compared here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RestoredAction {
    Dismiss,
    Acknowledge,
    Mute,
    Snooze(i64),
}

/// Reminder state for one meeting occurrence.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OccurrenceState {
    suppression: Suppression,
    /// End of the occurrence when the state was written. Used to prune and to
    /// expire an acknowledgement.
    event_end: i64,
    /// Material context of the restored record: room, RSVP, event type and every
    /// link. `None` for a decision the alert surface made, because [`Meeting`]
    /// cannot carry those fields.
    #[serde(default)]
    material: Option<String>,
}

/// One occurrence with the lead time it was scheduled under.
#[derive(Clone, Debug)]
struct Reminder {
    meeting: Meeting,
    lead_seconds: i64,
    /// How this occurrence groups. Proof of an iCalendar identity comes only
    /// from a normalized event, so it is recorded here at reconcile time and
    /// never re-derived from [`Meeting`], whose id names the source event.
    copy: CopyKey,
    /// The complete material context of this member: room, RSVP, event type and
    /// every link. A decision taken from the alert surface stores its own
    /// context, so a later room change retires it exactly like an imported one.
    material: Option<String>,
}

/// Identity of one event seen through possibly several calendars.
///
/// Swift's `CopyIdentity` is built from the provider, the iCalendar UID, the
/// original start of the recurring instance and the current times. It carries
/// neither the account, the calendar nor the provider event id, so two accounts
/// that hold true copies of one meeting raise one alert; Swift
/// `ReminderSchedulerTests.trueCopyMembersPreserveOwnFingerprintInputs` pins that.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CopyKey {
    /// A verified iCalendar occurrence: one series instance or one single
    /// event, wherever it is copied. The identity survives a different
    /// account, a different calendar and a different provider event id,
    /// because the copies really are the same meeting.
    ///
    /// There is no provider field: the engine only reads Google payloads, so
    /// the provider is constant and cannot separate two copies.
    Verified {
        uid: String,
        /// Start of the instance this one replaces; absent for a single event,
        /// whose current start already completes the identity.
        origin: Option<i64>,
        start: i64,
        end: i64,
    },
    /// A raw occurrence: the account-scoped id, so the same raw id in two
    /// accounts never merges. Every occurrence passed to
    /// [`Scheduler::reconcile`] is raw, whatever its id looks like.
    Raw {
        account: String,
        id: String,
        start: i64,
        end: i64,
    },
}

impl CopyKey {
    fn raw(meeting: &Meeting) -> Self {
        Self::Raw {
            account: meeting.account.clone(),
            id: meeting.id.clone(),
            start: meeting.start,
            end: meeting.end,
        }
    }
}

/// What one member of a copy group hands to a shared reminder decision.
///
/// Swift stores this per member: the occurrence's own fingerprint and the
/// context that fingerprint cannot see. A shared action writes each member's
/// own values, so a copy that was retitled locally still alerts on its own.
struct MemberState {
    fingerprint: String,
    event_end: i64,
    material: Option<String>,
}

/// Schedules reminders from meeting occurrences.
///
/// ```ignore
/// let mut scheduler = Scheduler::default();
/// scheduler.reconcile(&meetings, now, lead_seconds);
/// for meeting in scheduler.due(now) { /* alert */ }
/// ```
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scheduler {
    /// Durable reminder state, keyed by account, calendar and event id.
    states: BTreeMap<String, OccurrenceState>,
    /// Time of the previous reconciliation, used to detect a wake from sleep.
    #[serde(default)]
    last_tick: Option<i64>,
    /// Time of the last wake catch-up, cleared by the next regular tick.
    #[serde(default)]
    woke_at: Option<i64>,
    /// Computed reminders. Rebuilt by `reconcile`; never persisted.
    #[serde(skip)]
    reminders: Vec<Reminder>,
}

impl Scheduler {
    /// Keep decisions for the confirmed inventory, including paused accounts.
    /// A refresh alone cannot do this: it may omit a temporarily hidden meeting.
    pub fn retain_accounts(&mut self, keep: impl Fn(&str) -> bool) -> bool {
        let before = self.states.len();
        self.reminders.retain(|r| keep(&r.meeting.account));
        self.states.retain(|key, _| {
            // Read only the length-prefixed account. IDs can contain `|` or `:`.
            let Some((length, rest)) = key.split_once(':') else {
                return false;
            };
            let Ok(length) = length.parse::<usize>() else {
                return false;
            };
            rest.as_bytes().get(length) == Some(&b'|') && rest.get(..length).is_some_and(&keep)
        });
        before != self.states.len()
    }

    /// Rebuilds the reminder list from the current meetings.
    ///
    /// An occurrence is dropped when it ended, when its dismissal still matches
    /// its material fingerprint, and when its snooze is still ahead. A snooze
    /// is clamped to the danger point of the occurrence's current start, so a
    /// meeting moved earlier re-clamps an existing snooze and a meeting moved
    /// later never extends it.
    ///
    /// A gap of more than [`WAKE_GAP_SECONDS`] since the previous call records a
    /// wake: meetings that became due while asleep still fire, and meetings
    /// whose end passed while asleep do not.
    pub fn reconcile(&mut self, meetings: &[Meeting], now: i64, lead_seconds: i64) {
        self.reconcile_with_leads(
            meetings,
            now,
            |_| lead_seconds,
            |_, meeting| CopyKey::raw(meeting),
            |_, _| None,
        );
    }

    /// Apply calendar filters before discarding provider metadata.
    pub fn reconcile_events(
        &mut self,
        events: &[crate::calendar::NormalizedEvent],
        now: i64,
        preferences: &crate::Preferences,
    ) {
        let mut leads = BTreeMap::new();
        let mut copies = Vec::with_capacity(events.len());
        let mut materials = Vec::with_capacity(events.len());
        let mut meetings = Vec::with_capacity(events.len());
        for event in events {
            // A verified dismissal or join is bound to the context the record was
            // written against, so check it while the event still carries it, and
            // for excluded events too: Swift reconciles the raw fetched list.
            let meeting = Self::meeting_for_event(event);
            self.retire_changed_material(&meeting, event);
            let decision = crate::rules::evaluate(event, preferences);
            if !decision.enabled {
                continue;
            }
            leads.insert(state_key(&meeting), decision.lead_seconds);
            copies.push(copy_key_for_event(event, &meeting));
            materials.push(Some(material_context(event)));
            meetings.push(meeting);
        }
        self.reconcile_with_leads(
            &meetings,
            now,
            |meeting| leads[&state_key(meeting)],
            |index, _| copies[index].clone(),
            |index, _| materials[index].clone(),
        );
    }

    /// Resolve a source occurrence to its scheduler identity before applying an action.
    ///
    /// The identity is the source event's own id, like Swift `OccurrenceKey`: the
    /// account, the calendar, the provider event id and the original start of a
    /// recurring instance. It names durable state, so two events that share an
    /// iCalendar UID — a copied series, a forwarded invitation — still keep their
    /// own mute, snooze and dismissal even when Google reports no origin.
    ///
    /// Grouping is a separate identity. `copy_key_for_event` reads the UID, the
    /// recurrence origin and the current times exactly like Swift `CopyIdentity`,
    /// and it is the only thing that can merge occurrences. No id string proves a
    /// group, so this function never rewrites the id.
    pub fn meeting_for_event(event: &crate::calendar::NormalizedEvent) -> Meeting {
        event.to_meeting()
    }

    /// Rebuild reminders, taking each occurrence's lead time, copy group and
    /// material context from the caller, indexed by position in `meetings`.
    /// [`CopyKey`] and the context are parameters because only a normalized event
    /// proves an iCalendar identity or carries a room; a raw [`Meeting`] cannot.
    /// They are indexed rather than looked up by state key, because two
    /// occurrences can share a state key while disagreeing on their times, and
    /// those are different copy groups.
    fn reconcile_with_leads(
        &mut self,
        meetings: &[Meeting],
        now: i64,
        lead: impl Fn(&Meeting) -> i64,
        copy: impl Fn(usize, &Meeting) -> CopyKey,
        material: impl Fn(usize, &Meeting) -> Option<String>,
    ) {
        self.woke_at = match self.last_tick {
            Some(last) if now.saturating_sub(last) > WAKE_GAP_SECONDS => Some(now),
            _ => None,
        };
        self.last_tick = Some(now);

        // Swift `reconcileSnoozes`: the stored snooze never sits past the
        // danger point of the occurrence as it stands now.
        for meeting in meetings {
            if meeting.end <= now {
                continue;
            }
            let Some(state) = self.states.get_mut(&state_key(meeting)) else {
                continue;
            };
            state.event_end = meeting.end;
            // Swift `reconcileSnoozes`: the stored snooze never sits past the
            // danger point of the occurrence as it stands now.
            if let Some(until) = state.suppression.snooze_deadline() {
                let danger = danger_point(meeting);
                if until > danger {
                    state.suppression = Suppression::Snoozed { until: danger };
                }
            }
            // Swift `reconcileAcknowledgements`: a join holds only while the
            // meeting is unchanged and still running.
            let current = fingerprint(meeting);
            let retired = match &state.suppression {
                Suppression::Acknowledged {
                    fingerprint: stored,
                } => *stored != current || state.event_end <= now,
                _ => false,
            };
            if retired {
                state.suppression = Suppression::None;
            }
        }

        self.reminders.clear();
        let mut live = BTreeSet::new();
        for (index, meeting) in meetings.iter().enumerate() {
            if meeting.end <= now {
                continue;
            }
            let key = state_key(meeting);
            live.insert(key.clone());
            let state = self.states.get(&key);
            if state.is_some_and(|state| state.suppression.is_dismissed(meeting)) {
                continue;
            }
            self.reminders.push(Reminder {
                meeting: meeting.clone(),
                lead_seconds: lead(meeting).max(0),
                copy: copy(index, meeting),
                material: material(index, meeting),
            });
        }

        // Keep state that can still matter: a live occurrence, or one whose end
        // has not passed yet. Everything else can never fire again.
        self.states
            .retain(|key, state| live.contains(key) || state.event_end > now);
    }

    /// Meetings whose reminder is due now, one per event.
    ///
    /// Copies of one event collapse into the earliest-firing copy. A reminder
    /// stays due on every call until it is dismissed, snoozed, acknowledged,
    /// muted or the meeting ends, so a caller that alerts repeatedly must act on
    /// the reminder.
    pub fn due(&self, now: i64) -> Vec<Meeting> {
        self.due_with_acknowledgements(now, false)
    }

    /// Include acknowledged meetings for fallback presentation without changing state.
    pub fn due_with_acknowledgements(&self, now: i64, include_acknowledged: bool) -> Vec<Meeting> {
        let mut representatives: BTreeMap<CopyKey, &Reminder> = BTreeMap::new();
        for reminder in &self.reminders {
            if reminder.meeting.end <= now
                || self.is_dismissed(reminder)
                || (!include_acknowledged && self.is_acknowledged(&reminder.meeting))
                || self.is_muted(&reminder.meeting)
            {
                continue;
            }
            let fire_at = self.fire_at(reminder);
            representatives
                .entry(reminder.copy.clone())
                .and_modify(|current| {
                    if ordering(reminder, fire_at) < ordering(current, self.fire_at(current)) {
                        *current = reminder;
                    }
                })
                .or_insert(reminder);
        }
        let mut due: Vec<(i64, &Reminder)> = representatives
            .into_values()
            .map(|reminder| (self.fire_at(reminder), reminder))
            .filter(|(fire_at, _)| *fire_at <= now)
            .collect();
        due.sort_by(|first, second| ordering(first.1, first.0).cmp(&ordering(second.1, second.0)));
        due.into_iter()
            .map(|(_, reminder)| reminder.meeting.clone())
            .collect()
    }

    /// True while this occurrence is a live reminder suppressed by a join acknowledgement.
    ///
    /// [`Self::due_with_acknowledgements`] answers per copy group and names one
    /// representative, so a copy the alert surface did not present never appears there.
    /// This asks the occurrence itself, which is what the agenda row of every member of a
    /// verified copy group needs to offer "alert again": a join is the only suppression a
    /// person can take back, and Swift stores it per occurrence.
    ///
    /// A dismissal, a snooze or a mute is a different suppression and answers false, as does
    /// an occurrence the last reconcile did not keep. The caller still owns the end-of-meeting
    /// check, exactly like the other queries.
    pub fn acknowledges(&self, meeting: &Meeting) -> bool {
        self.is_acknowledged(meeting)
            && self
                .reminders
                .iter()
                .any(|reminder| same_occurrence(&reminder.meeting, meeting))
    }

    /// Suppresses the reminder the meeting is presented as.
    ///
    /// The dismissal holds while the meeting keeps its material fields, so a
    /// retitled, retimed, relinked, moved-to-another-room or re-RSVPed meeting
    /// alerts again. Copies of the same event are suppressed too. Dismissing
    /// replaces any snooze or join, and a mute outranks it because a mute
    /// survives a change.
    pub fn dismiss(&mut self, meeting: &Meeting) {
        let targets = self.copy_targets(meeting);
        for (key, member) in &targets {
            let state = self.states.entry(key.clone()).or_default();
            state.event_end = member.event_end;
            if !state.suppression.is_muted() {
                state.material = member.material.clone();
                state.suppression = Suppression::Dismissed {
                    fingerprint: member.fingerprint.clone(),
                };
            }
        }
        self.reminders
            .retain(|reminder| !targets.contains_key(&state_key(&reminder.meeting)));
    }

    /// Records that the person joined the meeting, so the reminder stops.
    ///
    /// The acknowledgement is held by material fingerprint and event end, like
    /// Swift `ReminderStateStore.acknowledge`: a retitled, retimed or relinked
    /// meeting alerts again, and the acknowledgement dies with the meeting.
    /// [`Scheduler::clear_acknowledgement`] retracts it, which is the "alert
    /// again" action.
    ///
    /// A join replaces a snooze; a dismissed or muted meeting refuses it. The
    /// reminder itself is kept, so clearing brings it back without another
    /// reconcile. The recorded context lets a join retire when the room, RSVP,
    /// event type or a link changes, the fields the fingerprint cannot see.
    pub fn acknowledge(&mut self, meeting: &Meeting) {
        for (key, member) in self.copy_targets(meeting) {
            let state = self.states.entry(key).or_default();
            state.event_end = member.event_end;
            if matches!(
                state.suppression,
                Suppression::None | Suppression::Snoozed { .. } | Suppression::Acknowledged { .. }
            ) {
                state.material = member.material;
                state.suppression = Suppression::Acknowledged {
                    fingerprint: member.fingerprint,
                };
            }
        }
    }

    /// Retracts a join acknowledgement so the reminder appears again.
    ///
    /// Swift `clearAcknowledgement`: does nothing when no acknowledgement is
    /// stored, and leaves a dismissal, snooze or mute untouched. A snooze that
    /// the join replaced is not restored.
    pub fn clear_acknowledgement(&mut self, meeting: &Meeting) {
        for key in self.copy_targets(meeting).into_keys() {
            if let Some(state) = self.states.get_mut(&key) {
                if matches!(state.suppression, Suppression::Acknowledged { .. }) {
                    state.suppression = Suppression::None;
                    state.material = None;
                }
            }
        }
    }

    /// Silences the meeting until it ends.
    ///
    /// Swift `muteUntilEventEnd` has no fingerprint and no undo: the mute holds
    /// even when the meeting is retitled or retimed, and the occurrence is
    /// dropped for good once it ends. Copies of the same event are muted too.
    pub fn mute(&mut self, meeting: &Meeting) {
        for (key, member) in self.copy_targets(meeting) {
            let state = self.states.entry(key).or_default();
            state.event_end = member.event_end;
            state.suppression = Suppression::Muted;
            state.material = None;
        }
    }

    /// Restores one durable decision for exactly this occurrence.
    ///
    /// Unlike the alert actions this writes one state key and touches no sibling
    /// copy, because a restored record is scoped to one occurrence: the caller
    /// verified the record's fingerprint against `meeting` and restores each
    /// copy's record itself. A restore replaces the decision that key held; the
    /// record is the durable truth.
    ///
    /// A restored snooze is clamped to the danger point like [`Scheduler::snooze`].
    /// A dismissal or join records the engine's fingerprint of `meeting` and the
    /// material context of `event` — the room, RSVP, event type and every link,
    /// which [`Meeting`] cannot carry — so [`Scheduler::reconcile_events`] can
    /// retire it when any of them changes. A mute and a snooze are not
    /// context-bound: they hold until the occurrence ends.
    pub(crate) fn restore_scoped(
        &mut self,
        meeting: &Meeting,
        action: RestoredAction,
        event: &crate::calendar::NormalizedEvent,
    ) {
        let value = fingerprint(meeting);
        let suppression = match action {
            RestoredAction::Dismiss => Suppression::Dismissed { fingerprint: value },
            RestoredAction::Acknowledge => Suppression::Acknowledged { fingerprint: value },
            RestoredAction::Mute => Suppression::Muted,
            RestoredAction::Snooze(until) => Suppression::Snoozed {
                until: until.min(danger_point(meeting)),
            },
        };
        let state = self.states.entry(state_key(meeting)).or_default();
        state.event_end = meeting.end;
        state.suppression = suppression;
        state.material = Some(material_context(event));
    }

    /// Moves the reminder to `until`, clamped to the danger point of the
    /// meeting start.
    ///
    /// A snooze past the danger point is refused by clamping, never by
    /// dropping: the reminder then fires ten seconds before the meeting. A
    /// joined, dismissed or muted meeting refuses the snooze, because that
    /// decision already ended the reminder; Swift's lookup finds no reminder
    /// there either.
    pub fn snooze(&mut self, meeting: &Meeting, until: i64) {
        let until = until.min(danger_point(meeting));
        for (key, member) in self.copy_targets(meeting) {
            let state = self.states.entry(key).or_default();
            if matches!(
                state.suppression,
                Suppression::None | Suppression::Snoozed { .. }
            ) {
                state.event_end = member.event_end;
                state.material = None;
                state.suppression = Suppression::Snoozed { until };
            }
        }
    }

    /// The next moment a reminder fires or a meeting ends, whichever is first.
    ///
    /// The caller uses this to arm its timer. `None` means nothing is pending.
    pub fn next_action_at(&self, now: i64) -> Option<i64> {
        self.reminders
            .iter()
            .filter(|reminder| {
                reminder.meeting.end > now
                    && !self.is_dismissed(reminder)
                    && !self.is_acknowledged(&reminder.meeting)
                    && !self.is_muted(&reminder.meeting)
            })
            .flat_map(|reminder| [self.fire_at(reminder), reminder.meeting.end])
            .filter(|moment| *moment > now)
            .min()
    }

    /// Due meetings grouped into clusters that overlap in time.
    ///
    /// Two meetings that overlap share a cluster even when they do not overlap
    /// each other directly, matching Swift `overlaps(in:)`.
    pub fn overlaps(&self, now: i64) -> Vec<Vec<Meeting>> {
        let mut meetings = self.due(now);
        meetings.sort_by(|first, second| {
            (
                first.start,
                first.end,
                first.id.as_str(),
                first.calendar.as_str(),
            )
                .cmp(&(
                    second.start,
                    second.end,
                    second.id.as_str(),
                    second.calendar.as_str(),
                ))
        });
        let mut clusters: Vec<Vec<Meeting>> = Vec::new();
        for meeting in meetings {
            if let Some(cluster) = clusters.last_mut() {
                let latest_end = cluster
                    .iter()
                    .map(|member| member.end)
                    .max()
                    .unwrap_or(meeting.end);
                if meeting.start < latest_end {
                    cluster.push(meeting);
                    continue;
                }
            }
            clusters.push(vec![meeting]);
        }
        clusters
    }

    /// Time of the last wake catch-up: the previous tick was more than
    /// [`WAKE_GAP_SECONDS`] ago. The next regular tick clears it.
    pub fn woke_at(&self) -> Option<i64> {
        self.woke_at
    }

    fn is_dismissed(&self, reminder: &Reminder) -> bool {
        self.states
            .get(&state_key(&reminder.meeting))
            .is_some_and(|state| state.suppression.is_dismissed(&reminder.meeting))
    }

    fn is_acknowledged(&self, meeting: &Meeting) -> bool {
        self.states
            .get(&state_key(meeting))
            .is_some_and(|state| state.suppression.is_acknowledged(meeting))
    }

    fn is_muted(&self, meeting: &Meeting) -> bool {
        self.states
            .get(&state_key(meeting))
            .is_some_and(|state| state.suppression.is_muted())
    }

    /// Fire time of one reminder: the decision's snooze deadline, else the lead
    /// time of the occurrence.
    ///
    /// Derived, never stored beside the decision, so no action can leave a stale
    /// deadline behind for the next read.
    fn fire_at(&self, reminder: &Reminder) -> i64 {
        match self
            .states
            .get(&state_key(&reminder.meeting))
            .and_then(|state| state.suppression.snooze_deadline())
        {
            Some(until) => until.min(danger_point(&reminder.meeting)),
            None => reminder.meeting.start.saturating_sub(reminder.lead_seconds),
        }
    }

    /// Retires a verified dismissal or join when the context it was restored
    /// against has changed.
    ///
    /// A mute and a snooze are not context-bound: they hold until the occurrence
    /// ends, so they survive every material change.
    fn retire_changed_material(
        &mut self,
        meeting: &Meeting,
        event: &crate::calendar::NormalizedEvent,
    ) {
        let Some(state) = self.states.get_mut(&state_key(meeting)) else {
            return;
        };
        let Some(stored) = state.material.as_deref() else {
            return;
        };
        if stored == material_context(event).as_str() {
            return;
        }
        if matches!(
            state.suppression,
            Suppression::Acknowledged { .. } | Suppression::Dismissed { .. }
        ) {
            state.suppression = Suppression::None;
        }
    }

    /// State updates for every occurrence the meeting is presented as: the
    /// meeting itself plus the copies that currently form one reminder. Each
    /// member keeps its own fingerprint and its own material context, as Swift
    /// keeps one `MaterialChangeFingerprint` per `reminder.members` entry.
    fn copy_targets(&self, meeting: &Meeting) -> BTreeMap<String, MemberState> {
        // The presented occurrence brings its recorded group; an occurrence the
        // last reconcile never saw is raw, so it can only ever touch itself.
        let group = self
            .reminders
            .iter()
            .find(|reminder| same_occurrence(&reminder.meeting, meeting))
            .map_or_else(|| CopyKey::raw(meeting), |reminder| reminder.copy.clone());
        let mut targets = BTreeMap::new();
        targets.insert(
            state_key(meeting),
            MemberState {
                fingerprint: fingerprint(meeting),
                event_end: meeting.end,
                material: self.material_of(meeting),
            },
        );
        for reminder in &self.reminders {
            if reminder.copy == group {
                targets.insert(
                    state_key(&reminder.meeting),
                    MemberState {
                        fingerprint: fingerprint(&reminder.meeting),
                        event_end: reminder.meeting.end,
                        material: reminder.material.clone(),
                    },
                );
            }
        }
        targets
    }

    /// The complete material context the last reconcile recorded for an occurrence.
    fn material_of(&self, meeting: &Meeting) -> Option<String> {
        self.reminders
            .iter()
            .find(|reminder| same_occurrence(&reminder.meeting, meeting))
            .and_then(|reminder| reminder.material.clone())
    }
}

fn danger_point(meeting: &Meeting) -> i64 {
    meeting.start.saturating_sub(DANGER_POINT_SECONDS)
}

/// Reminder ordering: fire time, then event id, then a stable tie-break.
fn ordering(reminder: &Reminder, fire_at: i64) -> (i64, &str, &str, &str, i64, i64) {
    (
        fire_at,
        reminder.meeting.id.as_str(),
        reminder.meeting.calendar.as_str(),
        reminder.meeting.account.as_str(),
        reminder.meeting.start,
        reminder.meeting.end,
    )
}

/// State key: account, calendar and event id, length-prefixed so that values
/// containing a separator cannot collide with another occurrence. This is
/// Swift's `OccurrenceKey`: the same event copied into two calendars carries
/// one state per copy, so each copy keeps its own fingerprint.
fn state_key(meeting: &Meeting) -> String {
    format!(
        "{}:{}|{}:{}|{}:{}",
        meeting.account.len(),
        meeting.account,
        meeting.calendar.len(),
        meeting.calendar,
        meeting.id.len(),
        meeting.id
    )
}

/// The iCalendar identity an event proves, or nothing when it proves none.
///
/// Swift `CopyIdentity.init` returns nil without a non-blank `iCalUID`, and nil
/// for a recurring instance whose original start Google did not report. The same
/// two guards decide both the [`Meeting::id`] that [`Scheduler::meeting_for_event`]
/// builds and the [`CopyKey`] that groups copies, so one occurrence can never be
/// identified one way and grouped another.
fn verified_ical_identity(
    event: &crate::calendar::NormalizedEvent,
) -> Option<(String, Option<i64>)> {
    let uid = event
        .ical_uid
        .as_deref()
        .filter(|uid| !uid.trim().is_empty())?;
    // Never merge a recurring instance whose recurrence origin is missing.
    if event.recurring_event_id.is_some() && event.original_start.is_none() {
        return None;
    }
    Some((uid.to_string(), event.original_start))
}

/// The copy group of one normalized event.
///
/// Two accounts, calendars or provider event ids that hold copies of one event
/// share this key, so they raise one alert. An event without a verified identity
/// keeps its raw, account-scoped key.
fn copy_key_for_event(event: &crate::calendar::NormalizedEvent, meeting: &Meeting) -> CopyKey {
    match verified_ical_identity(event) {
        Some((uid, origin)) => CopyKey::Verified {
            uid,
            origin,
            start: meeting.start,
            end: meeting.end,
        },
        None => CopyKey::raw(meeting),
    }
}

/// True when both describe the same occurrence, times included.
fn same_occurrence(first: &Meeting, second: &Meeting) -> bool {
    first.start == second.start
        && first.end == second.end
        && first.account == second.account
        && first.calendar == second.calendar
        && first.id == second.id
}

/// Digest of the fields a person sees and acts on, matching Swift
/// `materialFingerprint`: start, end, meeting link, calendar and title.
///
/// FNV-1a is used because the value must stay identical across runs without
/// pulling a crypto crate into a crate that only hashes local data.
fn fingerprint(meeting: &Meeting) -> String {
    let start = meeting.start.to_string();
    let end = meeting.end.to_string();
    digest(&[
        start.as_str(),
        end.as_str(),
        meeting.join_url.as_deref().unwrap_or(""),
        meeting.calendar.as_str(),
        meeting.title.as_str(),
    ])
}

/// The material context Swift folds into its fingerprint but [`Meeting`] drops:
/// the room, the RSVP, the event type and every link, not only the join URL.
fn material_context(event: &crate::calendar::NormalizedEvent) -> String {
    let mut links: Vec<String> = event
        .links()
        .iter()
        .map(MeetingLink::normalized_url)
        .collect();
    links.sort();
    let joined = links.join("|");
    digest(&[
        joined.as_str(),
        event.meeting_room.as_deref().unwrap_or(""),
        event.event_type.as_str(),
        event.rsvp.as_str(),
    ])
}

/// FNV-1a over the pieces, separated like Swift's fingerprint input.
fn digest(pieces: &[&str]) -> String {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    for piece in pieces {
        for byte in piece.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(PRIME);
        }
        // Same separator as Swift's fingerprint input.
        hash ^= 0x1f;
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::{parse_events, EventType, NormalizedEvent, Rsvp};
    use crate::links::{LinkKind, LinkSource, MeetingLink};
    use std::slice::from_ref;

    const BASE: i64 = 1_700_000_000;

    fn meeting(id: &str, account: &str, calendar: &str, start: i64, end: i64) -> Meeting {
        Meeting {
            id: id.to_string(),
            account: account.to_string(),
            calendar: calendar.to_string(),
            title: format!("Synthetic {id}"),
            start,
            end,
            join_url: None,
        }
    }

    fn keys(meetings: &[Meeting]) -> Vec<(String, String)> {
        meetings
            .iter()
            .map(|meeting| (meeting.account.clone(), meeting.id.clone()))
            .collect()
    }

    #[test]
    fn reminder_fires_one_lead_time_before_start() {
        let mut scheduler = Scheduler::default();
        let event = meeting("lead", "account", "primary", BASE + 600, BASE + 2_400);

        scheduler.reconcile(from_ref(&event), BASE, 120);

        assert!(scheduler.due(BASE + 479).is_empty());
        assert_eq!(scheduler.due(BASE + 480), vec![event]);
    }

    #[test]
    fn ended_meetings_never_fire() {
        let mut scheduler = Scheduler::default();
        let ended = meeting("ended", "account", "primary", BASE - 120, BASE);

        scheduler.reconcile(from_ref(&ended), BASE, 120);

        assert!(scheduler.due(BASE).is_empty());
        assert!(scheduler.next_action_at(BASE).is_none());
    }

    #[test]
    fn snooze_is_clamped_to_ten_seconds_before_start() {
        let mut scheduler = Scheduler::default();
        let event = meeting("snooze", "account", "primary", BASE + 90, BASE + 1_890);
        scheduler.reconcile(from_ref(&event), BASE, 120);

        scheduler.snooze(&event, BASE + 300);

        assert!(scheduler.due(BASE + 79).is_empty());
        assert_eq!(scheduler.due(BASE + 80), vec![event]);
    }

    #[test]
    fn a_meeting_moved_earlier_reclamps_an_existing_snooze() {
        for elapsed in [49, 50, 51, 55, 75] {
            let mut scheduler = Scheduler::default();
            let original = meeting("moved", "account", "primary", BASE + 600, BASE + 2_400);
            scheduler.reconcile(from_ref(&original), BASE, 120);
            scheduler.snooze(&original, BASE + 300);
            let moved = meeting("moved", "account", "primary", BASE + 60, BASE + 1_860);

            scheduler.reconcile(from_ref(&moved), BASE + elapsed, 120);

            let expected = if elapsed >= 50 { vec![moved] } else { vec![] };
            assert_eq!(scheduler.due(BASE + elapsed), expected, "elapsed {elapsed}");
        }
    }

    #[test]
    fn a_meeting_moved_later_does_not_extend_the_snooze() {
        let mut scheduler = Scheduler::default();
        let original = meeting("postponed", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(from_ref(&original), BASE, 120);
        scheduler.snooze(&original, BASE + 300);
        let moved = meeting(
            "postponed",
            "account",
            "primary",
            BASE + 1_800,
            BASE + 3_600,
        );

        for elapsed in [299, 300, 301] {
            scheduler.reconcile(from_ref(&moved), BASE + elapsed, 120);
            let expected = if elapsed >= 300 {
                vec![moved.clone()]
            } else {
                vec![]
            };
            assert_eq!(scheduler.due(BASE + elapsed), expected, "elapsed {elapsed}");
        }
    }

    #[test]
    fn a_snooze_clamped_by_an_earlier_move_is_not_restored() {
        let mut scheduler = Scheduler::default();
        let original = meeting("clamped", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(from_ref(&original), BASE, 120);
        scheduler.snooze(&original, BASE + 300);
        let earlier = meeting("clamped", "account", "primary", BASE + 60, BASE + 1_860);
        scheduler.reconcile(&[earlier], BASE + 55, 120);
        let later = meeting("clamped", "account", "primary", BASE + 600, BASE + 2_400);

        scheduler.reconcile(from_ref(&later), BASE + 60, 120);

        assert_eq!(scheduler.due(BASE + 60), vec![later]);
    }

    #[test]
    fn a_snooze_survives_a_repeated_reconcile() {
        let mut scheduler = Scheduler::default();
        let event = meeting("repeat", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(from_ref(&event), BASE, 120);
        scheduler.snooze(&event, BASE + 300);

        for elapsed in [100, 200, 290] {
            scheduler.reconcile(from_ref(&event), BASE + elapsed, 120);
            assert!(
                scheduler.due(BASE + elapsed).is_empty(),
                "elapsed {elapsed}"
            );
        }
        scheduler.reconcile(from_ref(&event), BASE + 300, 120);
        assert_eq!(scheduler.due(BASE + 300), vec![event]);
    }

    #[test]
    fn a_snooze_never_extends_past_the_meeting_start() {
        let mut scheduler = Scheduler::default();
        let event = meeting("late-snooze", "account", "primary", BASE + 20, BASE + 1_820);
        scheduler.reconcile(from_ref(&event), BASE, 120);

        scheduler.snooze(&event, BASE + 9_000);

        assert_eq!(scheduler.due(BASE + 9), vec![]);
        assert_eq!(scheduler.due(BASE + 10), vec![event]);
    }

    #[test]
    fn a_dismissal_holds_until_the_meeting_changes() {
        let mut scheduler = Scheduler::default();
        let event = meeting("dismiss", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(from_ref(&event), BASE, 120);
        assert_eq!(scheduler.due(BASE + 480), vec![event.clone()]);

        scheduler.dismiss(&event);
        assert!(scheduler.due(BASE + 480).is_empty());

        scheduler.reconcile(from_ref(&event), BASE + 480, 120);
        assert!(scheduler.due(BASE + 480).is_empty());

        let retitled = Meeting {
            title: "Synthetic revised title".to_string(),
            ..event.clone()
        };
        scheduler.reconcile(from_ref(&retitled), BASE + 480, 120);
        assert_eq!(scheduler.due(BASE + 480), vec![retitled]);
    }

    #[test]
    fn a_dismissal_is_per_account() {
        let mut scheduler = Scheduler::default();
        let first = meeting("shared", "one", "primary", BASE + 600, BASE + 2_400);
        let second = meeting("shared", "two", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(&[first.clone(), second.clone()], BASE, 120);
        assert_eq!(
            keys(&scheduler.due(BASE + 480)),
            keys(&[first.clone(), second.clone()])
        );

        scheduler.dismiss(&first);

        assert_eq!(keys(&scheduler.due(BASE + 480)), keys(&[second]));
    }

    #[test]
    fn a_snooze_is_per_account() {
        let mut scheduler = Scheduler::default();
        let first = meeting("shared", "one", "primary", BASE + 600, BASE + 2_400);
        let second = meeting("shared", "two", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(&[first.clone(), second.clone()], BASE, 120);

        scheduler.snooze(&first, BASE + 5_000);

        assert_eq!(keys(&scheduler.due(BASE + 480)), keys(&[second]));
    }

    #[test]
    fn a_snooze_clears_when_the_meeting_is_dismissed() {
        let mut scheduler = Scheduler::default();
        let event = meeting("both", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(from_ref(&event), BASE, 120);
        scheduler.snooze(&event, BASE + 300);

        scheduler.dismiss(&event);
        scheduler.reconcile(&[event], BASE + 480, 120);

        assert!(scheduler.due(BASE + 480).is_empty());
    }

    #[test]
    fn a_calendar_copy_yields_one_reminder() {
        let mut scheduler = Scheduler::default();
        let first = meeting("copy", "account", "primary", BASE + 600, BASE + 2_400);
        let second = meeting("copy", "account", "secondary", BASE + 600, BASE + 2_400);

        scheduler.reconcile(&[second.clone(), first.clone()], BASE, 120);

        assert_eq!(scheduler.due(BASE + 479), vec![]);
        assert_eq!(scheduler.due(BASE + 480), vec![first]);
    }

    #[test]
    fn dismissing_a_copy_suppresses_the_reminder() {
        let mut scheduler = Scheduler::default();
        let first = meeting("copy", "account", "primary", BASE + 600, BASE + 2_400);
        let second = meeting("copy", "account", "secondary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(&[first.clone(), second.clone()], BASE, 120);

        scheduler.dismiss(&first);
        scheduler.reconcile(&[first, second], BASE + 600, 120);

        assert!(scheduler.due(BASE + 600).is_empty());
    }

    #[test]
    fn stale_copy_times_stay_separate() {
        let mut scheduler = Scheduler::default();
        let first = meeting("copy", "account", "primary", BASE + 600, BASE + 2_400);
        let stale = meeting("copy", "account", "secondary", BASE + 600, BASE + 2_410);

        scheduler.reconcile(&[first.clone(), stale.clone()], BASE, 120);

        assert_eq!(scheduler.due(BASE + 600), vec![first, stale]);
    }

    #[test]
    fn same_identifier_in_two_accounts_never_groups() {
        let mut scheduler = Scheduler::default();
        let first = meeting("shared", "one", "primary", BASE + 600, BASE + 2_400);
        let second = meeting("shared", "two", "primary", BASE + 600, BASE + 2_400);

        scheduler.reconcile(&[first.clone(), second.clone()], BASE, 120);

        assert_eq!(scheduler.due(BASE + 480), vec![first, second]);
    }

    /// A second account's copy of one meeting: another provider event id,
    /// another calendar and a local title, but the same iCalendar identity.
    fn second_account_copy(event: &NormalizedEvent, title: &str) -> NormalizedEvent {
        let mut copy = event.clone();
        copy.account = "second-account".to_string();
        copy.calendar = "second-account::primary".to_string();
        copy.id = "evt-second-account".to_string();
        copy.title = title.to_string();
        copy
    }

    /// How many alerts the group of `events` raises at the first start.
    fn alerts_for(events: &[NormalizedEvent], now: i64) -> usize {
        let mut scheduler = Scheduler::default();
        scheduler.reconcile_events(events, now, &crate::Preferences::default());
        scheduler.due(events[0].start).len()
    }

    #[test]
    fn account_purge_preserves_the_other_verified_copy_after_restart() {
        let base = parsed_event();
        let copy = second_account_copy(&base, "Synthetic local title");
        let events = [base, copy];
        let prefs = crate::Preferences::default();
        let now = events[0].start;
        for removed in [0, 1] {
            let mut scheduler = Scheduler::default();
            scheduler.reconcile_events(&events, now, &prefs);
            let gone = Scheduler::meeting_for_event(&events[removed]);
            let kept = Scheduler::meeting_for_event(&events[1 - removed]);
            scheduler.dismiss(&gone);
            assert_eq!(scheduler.states.len(), 2);
            assert!(scheduler.retain_accounts(|id| id == kept.account));
            assert_eq!(scheduler.states.len(), 1);
            assert!(scheduler.states.contains_key(&state_key(&kept)));
            assert_eq!(scheduler.copy_targets(&kept).len(), 1);
            let bytes = serde_json::to_vec(&scheduler).unwrap();
            let mut restored: Scheduler = serde_json::from_slice(&bytes).unwrap();
            restored.reconcile_events(&events, now, &prefs);
            assert_eq!(restored.due(now), vec![gone]);
        }
    }

    #[test]
    fn verified_ical_copies_in_two_accounts_raise_one_alert() {
        let base = parsed_event();
        let now = base.start - 600;
        let preferences = crate::Preferences::default();
        let copy = second_account_copy(&base, "Synthetic local title");
        let first = Scheduler::meeting_for_event(&base);
        let second = Scheduler::meeting_for_event(&copy);
        assert_ne!(first.account, second.account);
        assert_ne!(first.calendar, second.calendar);
        assert_ne!(
            first.id, second.id,
            "each account's copy keeps its own source id for durable state"
        );
        assert_ne!(
            fingerprint(&first),
            fingerprint(&second),
            "each copy keeps its own material fingerprint"
        );

        let mut scheduler = Scheduler::default();
        scheduler.reconcile_events(&[base.clone(), copy.clone()], now, &preferences);

        let due = scheduler.due(base.start);
        assert_eq!(
            due.len(),
            1,
            "one meeting raises one alert, however many accounts hold a copy: {due:?}"
        );
        assert_eq!(
            due[0].id, first.id,
            "the alert presents one member of the group"
        );

        scheduler.dismiss(&due[0]);
        scheduler.reconcile_events(&[base.clone(), copy.clone()], base.start, &preferences);
        assert!(
            scheduler.due(base.start).is_empty(),
            "a dismissal reaches every copy of the group"
        );
        assert_eq!(
            scheduler.states.len(),
            2,
            "each copy keeps its own decision and fingerprint"
        );

        let snapshot = serde_json::to_string(&scheduler).expect("scheduler serializes");
        let mut restored: Scheduler =
            serde_json::from_str(&snapshot).expect("scheduler deserializes");
        restored.reconcile_events(&[base.clone(), copy.clone()], base.start, &preferences);
        assert!(
            restored.due(base.start).is_empty(),
            "the dismissed group stays dismissed after a restart"
        );
        assert_eq!(restored.states.len(), 2);

        let renamed = second_account_copy(&base, "Synthetic renamed copy");
        scheduler.reconcile_events(&[base.clone(), renamed.clone()], base.start, &preferences);
        assert_eq!(
            scheduler.due(base.start),
            vec![Scheduler::meeting_for_event(&renamed)],
            "the copy whose title changed alerts again while the other stays dismissed"
        );
    }

    #[test]
    fn each_member_of_a_verified_pair_answers_for_its_own_acknowledgement() {
        // The group is presented as one meeting. A join is written to every member, and Swift
        // reads it per occurrence, so every agenda row can offer "alert again".
        let base = parsed_event();
        let copy = second_account_copy(&base, "Synthetic local title");
        let events = [base, copy];
        let now = events[0].start;
        let preferences = crate::Preferences::default();
        let first = Scheduler::meeting_for_event(&events[0]);
        let second = Scheduler::meeting_for_event(&events[1]);
        let mut scheduler = Scheduler::default();
        scheduler.reconcile_events(&events, now, &preferences);

        assert!(
            !scheduler.acknowledges(&first) && !scheduler.acknowledges(&second),
            "nothing is acknowledged before the join"
        );
        assert_eq!(scheduler.due(now).len(), 1, "the pair raises one alert");

        scheduler.acknowledge(&first);
        assert!(
            scheduler.acknowledges(&first),
            "the member the alert presented"
        );
        assert!(
            scheduler.acknowledges(&second),
            "and the member it did not present"
        );
        assert!(scheduler.due(now).is_empty(), "the pair stops alerting");

        scheduler.clear_acknowledgement(&second);
        assert!(!scheduler.acknowledges(&first) && !scheduler.acknowledges(&second));
        assert_eq!(
            scheduler.due(now).len(),
            1,
            "clearing from either member re-arms the pair"
        );

        // Another suppression is not a join, so none of them offers "alert again".
        scheduler.dismiss(&second);
        assert!(
            !scheduler.acknowledges(&first) && !scheduler.acknowledges(&second),
            "a dismissal answers false for every member"
        );

        let mut muted = Scheduler::default();
        muted.reconcile_events(&events, now, &preferences);
        muted.acknowledge(&first);
        muted.mute(&second);
        assert!(
            !muted.acknowledges(&first) && !muted.acknowledges(&second),
            "a mute outranks the join"
        );
    }

    #[test]
    fn occurrences_without_a_verified_identity_stay_separate() {
        let base = parsed_event();
        let now = base.start - 600;

        // Two instances of one series that moved onto the same current time.
        let mut shifted = base.clone();
        shifted.recurring_event_id = Some("series@example.invalid".to_string());
        shifted.original_start = Some(base.start - 3_600);
        let mut moved = second_account_copy(&shifted, "Synthetic local title");
        moved.original_start = Some(base.start - 1_800);
        assert_eq!(
            alerts_for(&[shifted, moved], now),
            2,
            "instances with different original starts are different occurrences"
        );

        // A copy whose current start or end disagrees is stale, not a copy.
        let mut stale = second_account_copy(&base, "Synthetic local title");
        stale.start = base.start + 10;
        stale.end = base.end + 10;
        assert_eq!(
            alerts_for(&[base.clone(), stale], now),
            2,
            "copies with disagreeing current times stay separate"
        );

        // A recurring instance whose origin Google did not report.
        let mut originless = base.clone();
        originless.recurring_event_id = Some("series@example.invalid".to_string());
        let mut originless_copy = second_account_copy(&originless, "Synthetic local title");
        originless_copy.id = "evt-originless-copy".to_string();
        assert_eq!(
            alerts_for(&[originless.clone(), originless_copy], now),
            2,
            "a recurring instance without its origin never merges"
        );

        // The same originless instance in a second calendar of one account.
        let mut local = originless.clone();
        local.id = "evt-secondary".to_string();
        local.calendar = "account::secondary".to_string();
        assert_eq!(
            alerts_for(&[originless, local], now),
            2,
            "two raw occurrences without an origin stay separate"
        );

        // A blank UID is no identity at all.
        let mut blank = base.clone();
        blank.ical_uid = Some("   ".to_string());
        let blank_copy = second_account_copy(&blank, "Synthetic local title");
        assert_eq!(
            alerts_for(&[blank, blank_copy], now),
            2,
            "a whitespace-only UID is not an identity"
        );
    }

    #[test]
    fn a_raw_id_that_only_resembles_the_ical_encoding_never_groups() {
        for id in [
            "ical:standup",
            "google::one::primary::evt::0",
            "ical:12:short:None",
            "ical:0::None",
            "ical:3:   :None",
            "ical:9:standup:Sometimes",
        ] {
            let first = meeting(id, "one", "primary", BASE + 600, BASE + 2_400);
            let second = meeting(id, "two", "primary", BASE + 600, BASE + 2_400);

            let mut scheduler = Scheduler::default();
            scheduler.reconcile(&[first.clone(), second.clone()], BASE, 120);

            assert_eq!(
                scheduler.due(BASE + 480),
                vec![first, second],
                "{id} is a raw id, so the same id in two accounts stays apart"
            );
        }
    }

    #[test]
    fn a_raw_meeting_whose_id_is_the_exact_encoding_never_groups() {
        let first = meeting(
            "ical:3:uid:None",
            "one",
            "primary",
            BASE + 600,
            BASE + 2_400,
        );
        let second = meeting(
            "ical:3:uid:None",
            "two",
            "primary",
            BASE + 600,
            BASE + 2_400,
        );

        let mut scheduler = Scheduler::default();
        scheduler.reconcile(&[first.clone(), second.clone()], BASE, 120);

        assert_eq!(
            scheduler.due(BASE + 480),
            vec![first, second],
            "only a normalized event proves an identity; a raw meeting never merges"
        );
    }

    #[test]
    fn every_grouping_path_uses_the_verified_ical_identity() {
        #[derive(Clone, Copy, Debug)]
        enum GroupAction {
            Snooze,
            Acknowledge,
            Dismiss,
            Mute,
        }

        let base = parsed_event();
        let now = base.start - 600;
        let preferences = crate::Preferences::default();
        let copy = second_account_copy(&base, "Synthetic local title");
        let mut local = base.clone();
        local.id = "evt-secondary".to_string();
        local.calendar = "account::secondary".to_string();
        let events = [base.clone(), copy, local];
        let ids: Vec<String> = events
            .iter()
            .map(|event| Scheduler::meeting_for_event(event).id)
            .collect();
        for (index, id) in ids.iter().enumerate() {
            assert!(
                !ids[..index].contains(id) && !ids[index + 1..].contains(id),
                "every copy keeps its own source id for state"
            );
        }

        for action in [
            GroupAction::Snooze,
            GroupAction::Acknowledge,
            GroupAction::Dismiss,
            GroupAction::Mute,
        ] {
            let mut scheduler = Scheduler::default();
            scheduler.reconcile_events(&events, now, &preferences);
            let due = scheduler.due(base.start);
            assert_eq!(due.len(), 1, "{action:?}: the group raises one alert");
            assert_eq!(
                scheduler.due_with_acknowledgements(base.start, true).len(),
                1,
                "{action:?}: the fallback path sees the same group once"
            );
            assert_eq!(
                scheduler
                    .overlaps(base.start)
                    .iter()
                    .map(Vec::len)
                    .sum::<usize>(),
                1,
                "{action:?}: the overlap cluster holds the group once"
            );
            assert_eq!(
                scheduler.next_action_at(now),
                Some(base.start - preferences.default_lead_time),
                "{action:?}: the next action is the group's fire time"
            );

            match action {
                GroupAction::Snooze => scheduler.snooze(&due[0], now + 60),
                GroupAction::Acknowledge => scheduler.acknowledge(&due[0]),
                GroupAction::Dismiss => scheduler.dismiss(&due[0]),
                GroupAction::Mute => scheduler.mute(&due[0]),
            }
            scheduler.reconcile_events(&events, base.start, &preferences);
            assert!(
                scheduler.due(now).is_empty(),
                "{action:?} on one member silences the whole group"
            );
            assert_eq!(
                scheduler.states.len(),
                3,
                "{action:?}: every copy keeps its own decision"
            );
            if let GroupAction::Acknowledge = action {
                assert_eq!(
                    scheduler.due_with_acknowledgements(base.start, true).len(),
                    1,
                    "the fallback path still presents an acknowledged group once"
                );
            }

            let snapshot = serde_json::to_string(&scheduler).expect("scheduler serializes");
            let mut restored: Scheduler =
                serde_json::from_str(&snapshot).expect("scheduler deserializes");
            restored.reconcile_events(&events, base.start, &preferences);
            assert!(
                restored.due(now).is_empty(),
                "{action:?}: the decision survives a restart"
            );
            assert_eq!(restored.states.len(), 3);
            if let GroupAction::Snooze = action {
                assert_eq!(
                    restored.due(now + 60).len(),
                    1,
                    "the group returns once at the snooze deadline"
                );
            }
        }
    }

    #[test]
    fn a_scoped_restore_in_one_account_leaves_the_shared_alert() {
        let base = parsed_event();
        let now = base.start - 600;
        let preferences = crate::Preferences::default();
        let copy = second_account_copy(&base, "Synthetic local title");
        let first = Scheduler::meeting_for_event(&base);
        let mut scheduler = Scheduler::default();
        scheduler.reconcile_events(&[base.clone(), copy.clone()], now, &preferences);

        scheduler.restore_scoped(&first, RestoredAction::Dismiss, &base);

        assert_eq!(
            scheduler.states.len(),
            1,
            "a restored record stays scoped to its own copy"
        );
        scheduler.reconcile_events(&[base.clone(), copy.clone()], now, &preferences);
        let due = scheduler.due(base.start);
        assert_eq!(
            due.len(),
            1,
            "the group still alerts through the copy that holds no record"
        );
        assert_eq!(due[0].account, copy.account);
    }

    #[test]
    fn two_distinct_events_sharing_a_uid_keep_their_own_decisions() {
        let base = parsed_event();
        let now = base.start - 600;
        let preferences = crate::Preferences::default();
        // One calendar UID, no recurrence origin, different times: two events.
        let mut later = base.clone();
        later.id = "evt-later".to_string();
        later.start = base.start + 600;
        later.end = base.end + 600;

        let first = Scheduler::meeting_for_event(&base);
        let second = Scheduler::meeting_for_event(&later);
        assert_ne!(
            first.id, second.id,
            "a state key names the source event, not its iCalendar UID"
        );

        let mut scheduler = Scheduler::default();
        scheduler.reconcile_events(&[base.clone(), later.clone()], now, &preferences);
        assert_eq!(
            scheduler.due(later.start),
            vec![first.clone(), second.clone()],
            "two events that share a UID alert separately"
        );

        scheduler.mute(&first);
        scheduler.reconcile_events(&[base.clone(), later.clone()], now, &preferences);

        assert_eq!(
            scheduler.due(later.start),
            vec![second],
            "muting one event must not silence the other that shares its UID"
        );
        assert_eq!(
            scheduler.states.len(),
            1,
            "the decision belongs to one source event"
        );
    }

    #[test]
    fn a_native_decision_retires_on_a_material_change_after_a_restart() {
        let base = parsed_event();
        let now = base.start - 10;
        let preferences = permissive_preferences(&base.calendar);
        let meeting = Scheduler::meeting_for_event(&base);
        for action in [Step::Dismiss, Step::Acknowledge] {
            for change in CONTEXT_CHANGES {
                let mut changed = base.clone();
                change_context(&mut changed, change);
                let changed_meeting = Scheduler::meeting_for_event(&changed);
                assert_eq!(
                    fingerprint(&meeting),
                    fingerprint(&changed_meeting),
                    "{change:?} is invisible to the Meeting fingerprint"
                );

                let mut scheduler = Scheduler::default();
                scheduler.reconcile_events(from_ref(&base), now, &preferences);
                perform(&mut scheduler, &meeting, action);
                assert!(
                    scheduler.due(now).is_empty(),
                    "{action:?} suppresses the fresh alert"
                );

                // An alert-surface decision must survive a restart with the whole
                // context it was taken against, exactly like an imported record.
                let snapshot = serde_json::to_string(&scheduler).expect("scheduler serializes");
                let mut restored: Scheduler =
                    serde_json::from_str(&snapshot).expect("scheduler deserializes");
                restored.reconcile_events(from_ref(&changed), now, &preferences);

                assert_eq!(
                    restored.due(now),
                    vec![changed_meeting],
                    "{action:?} must re-alert when {change:?} changes"
                );
            }
        }

        // A non-material change keeps the decision.
        let mut note = base.clone();
        note.description = Some("Synthetic note without a link".to_string());
        note.updated_at = base.updated_at.map(|updated| updated + 600);
        let mut scheduler = Scheduler::default();
        scheduler.reconcile_events(from_ref(&base), now, &preferences);
        perform(&mut scheduler, &meeting, Step::Dismiss);
        let snapshot = serde_json::to_string(&scheduler).expect("scheduler serializes");
        let mut restored: Scheduler =
            serde_json::from_str(&snapshot).expect("scheduler deserializes");
        restored.reconcile_events(from_ref(&note), now, &preferences);
        assert!(
            restored.due(now).is_empty(),
            "a note or an update stamp is not material"
        );
    }

    #[test]
    fn a_wake_catches_up_running_meetings_and_drops_ended_ones() {
        let mut scheduler = Scheduler::default();
        let running = meeting("running", "account", "primary", BASE + 600, BASE + 20_000);
        let ended = meeting("ended", "account", "primary", BASE + 60, BASE + 120);
        scheduler.reconcile(&[running.clone(), ended.clone()], BASE, 120);
        assert_eq!(scheduler.woke_at(), None);

        let woke = BASE + 3 * 3_600;
        scheduler.reconcile(&[running.clone(), ended], woke, 120);

        assert_eq!(scheduler.woke_at(), Some(woke));
        assert_eq!(scheduler.due(woke), vec![running]);
    }

    #[test]
    fn a_regular_tick_is_not_a_wake() {
        let mut scheduler = Scheduler::default();
        let event = meeting("tick", "account", "primary", BASE + 600, BASE + 2_400);

        scheduler.reconcile(from_ref(&event), BASE, 120);
        scheduler.reconcile(from_ref(&event), BASE + 30, 120);
        assert_eq!(scheduler.woke_at(), None);

        scheduler.reconcile(from_ref(&event), BASE + 90, 120);
        assert_eq!(scheduler.woke_at(), None);

        scheduler.reconcile(&[event], BASE + 200, 120);
        assert_eq!(scheduler.woke_at(), Some(BASE + 200));
        scheduler.reconcile(&[], BASE + 230, 120);
        assert_eq!(scheduler.woke_at(), None);
    }

    #[test]
    fn overlaps_chain_transitively() {
        let mut scheduler = Scheduler::default();
        let first = meeting("first", "account", "primary", BASE + 300, BASE + 1_200);
        let bridged = meeting("bridged", "account", "primary", BASE + 900, BASE + 1_800);
        let chained = meeting("chained", "account", "primary", BASE + 1_500, BASE + 2_400);
        let separate = meeting("separate", "account", "primary", BASE + 3_000, BASE + 3_900);
        scheduler.reconcile(
            &[
                separate.clone(),
                chained.clone(),
                bridged.clone(),
                first.clone(),
            ],
            BASE,
            3_600,
        );

        let clusters = scheduler.overlaps(BASE);

        assert_eq!(clusters.len(), 2);
        assert_eq!(clusters[0], vec![first, bridged, chained]);
        assert_eq!(clusters[1], vec![separate]);
    }

    #[test]
    fn next_action_prefers_the_fire_time_then_the_end() {
        let mut scheduler = Scheduler::default();
        let event = meeting("next", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(from_ref(&event), BASE, 120);

        assert_eq!(scheduler.next_action_at(BASE), Some(BASE + 480));
        assert_eq!(scheduler.next_action_at(BASE + 480), Some(BASE + 2_400));

        scheduler.dismiss(&event);
        assert_eq!(scheduler.next_action_at(BASE), None);
    }

    #[test]
    fn dismissed_and_snoozed_state_survives_serialization() {
        let mut scheduler = Scheduler::default();
        let dismissed = meeting("dismissed", "account", "primary", BASE + 600, BASE + 2_400);
        let snoozed = meeting("snoozed", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(&[dismissed.clone(), snoozed.clone()], BASE, 120);
        scheduler.dismiss(&dismissed);
        scheduler.snooze(&snoozed, BASE + 900);

        let snapshot = serde_json::to_string(&scheduler).expect("scheduler serializes");
        let mut restored: Scheduler =
            serde_json::from_str(&snapshot).expect("scheduler deserializes");

        restored.reconcile(&[dismissed, snoozed.clone()], BASE + 480, 120);
        assert!(restored.due(BASE + 480).is_empty());
        restored.reconcile(from_ref(&snoozed), BASE + 900, 120);
        assert_eq!(restored.due(BASE + 900), vec![snoozed]);
    }

    #[test]
    fn a_restored_scheduler_rebuilds_reminders_on_reconcile() {
        let mut scheduler = Scheduler::default();
        let event = meeting("rebuild", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(from_ref(&event), BASE, 120);

        let snapshot = serde_json::to_string(&scheduler).expect("scheduler serializes");
        let mut restored: Scheduler =
            serde_json::from_str(&snapshot).expect("scheduler deserializes");

        assert!(restored.due(BASE + 480).is_empty());
        restored.reconcile(from_ref(&event), BASE + 480, 120);
        assert_eq!(restored.due(BASE + 480), vec![event]);
    }

    #[test]
    fn state_for_removed_occurrences_is_pruned() {
        let mut scheduler = Scheduler::default();
        let event = meeting("pruned", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(from_ref(&event), BASE, 120);
        scheduler.dismiss(&event);

        scheduler.reconcile(&[], BASE + 2_400, 120);

        let snapshot = serde_json::to_string(&scheduler).expect("scheduler serializes");
        let restored: Scheduler = serde_json::from_str(&snapshot).expect("scheduler deserializes");
        assert_eq!(restored.states.len(), 0);
    }

    #[test]
    fn the_fingerprint_ignores_identity_but_tracks_material_fields() {
        let base = meeting(
            "fingerprint",
            "account",
            "primary",
            BASE + 600,
            BASE + 2_400,
        );
        let other_account = Meeting {
            account: "other".to_string(),
            ..base.clone()
        };
        let linked = Meeting {
            join_url: Some("https://meet.example.invalid/synthetic".to_string()),
            ..base.clone()
        };

        assert_eq!(fingerprint(&base), fingerprint(&other_account));
        assert_ne!(fingerprint(&base), fingerprint(&linked));
    }

    #[test]
    fn a_scoped_restore_must_not_touch_the_sibling_copy() {
        let mut scheduler = Scheduler::default();
        let primary = meeting("copy", "account", "primary", BASE + 600, BASE + 2_400);
        let secondary = meeting("copy", "account", "secondary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(&[primary.clone(), secondary.clone()], BASE, 120);

        // A per-record restore of the join for the primary copy only.
        scheduler.restore_scoped(&primary, RestoredAction::Acknowledge, &parsed_event());

        assert_eq!(
            scheduler.due(BASE + 480),
            vec![secondary],
            "the sibling copy still has to alert"
        );
    }

    fn copy_pair() -> (Meeting, Meeting) {
        (
            meeting("copy", "account", "primary", BASE + 600, BASE + 2_400),
            meeting("copy", "account", "secondary", BASE + 600, BASE + 2_400),
        )
    }

    fn restored_actions() -> [RestoredAction; 4] {
        [
            RestoredAction::Dismiss,
            RestoredAction::Acknowledge,
            RestoredAction::Mute,
            RestoredAction::Snooze(BASE + 700),
        ]
    }

    fn restored_suppression(meeting: &Meeting, action: RestoredAction) -> Suppression {
        match action {
            RestoredAction::Dismiss => Suppression::Dismissed {
                fingerprint: fingerprint(meeting),
            },
            RestoredAction::Acknowledge => Suppression::Acknowledged {
                fingerprint: fingerprint(meeting),
            },
            RestoredAction::Mute => Suppression::Muted,
            RestoredAction::Snooze(until) => Suppression::Snoozed {
                until: until.min(danger_point(meeting)),
            },
        }
    }

    #[test]
    fn a_scoped_restore_writes_one_key_and_keeps_copies_apart() {
        let (primary, secondary) = copy_pair();
        let context = parsed_event();
        for action in restored_actions() {
            for (target, sibling) in [(&primary, &secondary), (&secondary, &primary)] {
                let mut scheduler = Scheduler::default();
                scheduler.reconcile(&[primary.clone(), secondary.clone()], BASE, 120);

                scheduler.restore_scoped(target, action, &context);

                assert_eq!(
                    scheduler.states.len(),
                    1,
                    "{action:?} on {} wrote more than its own key",
                    target.calendar
                );
                let state = scheduler
                    .states
                    .get(&state_key(target))
                    .expect("the restored key holds the decision");
                assert_eq!(state.suppression, restored_suppression(target, action));
                assert_eq!(state.event_end, target.end);

                // The sibling keeps its reminder, so the group still alerts at
                // the sibling's lead time.
                assert_eq!(
                    scheduler.due(BASE + 480),
                    vec![sibling.clone()],
                    "{action:?} on {} silenced its sibling",
                    target.calendar
                );

                // Persistence and reconcile keep the decision scoped.
                let snapshot = serde_json::to_string(&scheduler).expect("scheduler serializes");
                let mut restored: Scheduler =
                    serde_json::from_str(&snapshot).expect("scheduler deserializes");
                restored.reconcile(&[primary.clone(), secondary.clone()], BASE + 30, 120);
                assert_eq!(
                    restored.states.len(),
                    1,
                    "{action:?} on {} did not stay scoped through the round trip",
                    target.calendar
                );
                assert_eq!(
                    restored
                        .states
                        .get(&state_key(target))
                        .expect("the restored key survives")
                        .suppression,
                    restored_suppression(target, action),
                    "{action:?} on {} lost its decision",
                    target.calendar
                );
                assert_eq!(
                    restored.due(BASE + 480),
                    vec![sibling.clone()],
                    "{action:?} on {} came back through its sibling",
                    target.calendar
                );
            }
        }
    }

    #[test]
    fn a_restored_fingerprint_decision_retires_on_a_material_change() {
        let (primary, secondary) = copy_pair();
        let revised = Meeting {
            title: "Synthetic revised title".to_string(),
            ..primary.clone()
        };
        for action in [RestoredAction::Dismiss, RestoredAction::Acknowledge] {
            let mut scheduler = Scheduler::default();
            scheduler.reconcile(&[primary.clone(), secondary.clone()], BASE, 120);
            scheduler.restore_scoped(&primary, action, &parsed_event());

            scheduler.reconcile(&[revised.clone(), secondary.clone()], BASE + 60, 120);

            assert_eq!(
                scheduler.due(BASE + 480),
                vec![revised.clone()],
                "{action:?} should retire when the meeting changes"
            );
        }
    }

    #[test]
    fn a_restore_replaces_only_the_decision_for_that_key() {
        let (primary, secondary) = copy_pair();
        let mut scheduler = Scheduler::default();
        scheduler.reconcile(&[primary.clone(), secondary.clone()], BASE, 120);
        scheduler.mute(&primary);

        scheduler.restore_scoped(
            &primary,
            RestoredAction::Snooze(BASE + 700),
            &parsed_event(),
        );

        assert_eq!(
            scheduler
                .states
                .get(&state_key(&primary))
                .expect("the restored key")
                .suppression,
            restored_suppression(&primary, RestoredAction::Snooze(BASE + 700)),
            "the record replaces one key"
        );
        assert_eq!(
            scheduler
                .states
                .get(&state_key(&secondary))
                .expect("the muted sibling")
                .suppression,
            Suppression::Muted,
            "the muted sibling is left alone"
        );
        assert!(
            scheduler.due(BASE + 480).is_empty(),
            "the sibling is still muted"
        );
    }

    #[test]
    fn scoped_decisions_for_two_copies_stay_separate_through_persistence() {
        let (primary, secondary) = copy_pair();
        let mut scheduler = Scheduler::default();
        scheduler.reconcile(&[primary.clone(), secondary.clone()], BASE, 120);
        let context = parsed_event();
        scheduler.restore_scoped(&primary, RestoredAction::Dismiss, &context);
        scheduler.restore_scoped(&secondary, RestoredAction::Snooze(BASE + 700), &context);

        assert!(scheduler.due(BASE + 480).is_empty());
        assert_eq!(scheduler.due(BASE + 700), vec![secondary.clone()]);

        let snapshot = serde_json::to_string(&scheduler).expect("scheduler serializes");
        let mut restored: Scheduler =
            serde_json::from_str(&snapshot).expect("scheduler deserializes");
        restored.reconcile(&[primary, secondary.clone()], BASE + 730, 120);

        assert_eq!(
            restored.due(BASE + 730),
            vec![secondary],
            "the dismissed copy stays dismissed and the snoozed copy fires"
        );
        assert_eq!(restored.states.len(), 2);
    }

    fn parsed_event() -> NormalizedEvent {
        let payload = r#"{"items":[{"id":"evt-material",
            "iCalUID":"synthetic-material@example.invalid",
            "summary":"Synthetic standup",
            "start":{"dateTime":"2026-01-01T10:00:00Z"},
            "end":{"dateTime":"2026-01-01T11:00:00Z"},
            "location":"Synthetic room A",
            "conferenceData":{"entryPoints":[
                {"entryPointType":"video","uri":"https://meet.google.com/synthetic-room"}]}}]}"#;
        let mut page =
            parse_events(payload, "account", "primary").expect("synthetic payload parses");
        page.events.remove(0)
    }

    /// A change `Meeting` cannot see: it carries neither room, RSVP, event type
    /// nor secondary links.
    #[derive(Clone, Copy, Debug)]
    enum ContextChange {
        Room,
        Rsvp,
        EventType,
        SecondaryLink,
    }

    const CONTEXT_CHANGES: [ContextChange; 4] = [
        ContextChange::Room,
        ContextChange::Rsvp,
        ContextChange::EventType,
        ContextChange::SecondaryLink,
    ];

    fn change_context(event: &mut NormalizedEvent, change: ContextChange) {
        match change {
            ContextChange::Room => event.meeting_room = Some("Synthetic room B".to_string()),
            ContextChange::Rsvp => event.rsvp = Rsvp::Tentative,
            ContextChange::EventType => event.event_type = EventType::FocusTime,
            ContextChange::SecondaryLink => event.conference_links.push(
                MeetingLink::new(
                    "https://zoom.us/j/synthetic-secondary",
                    LinkKind::Zoom,
                    LinkSource::ConferenceMetadata,
                )
                .expect("synthetic link parses"),
            ),
        }
    }

    /// Defaults keep every event type except `default` and every RSVP except
    /// `declined` out of the reminder list, so widen them to observe the change.
    fn permissive_preferences(calendar: &str) -> crate::Preferences {
        let mut preferences = crate::Preferences::default();
        let mut settings = preferences.calendar_preference(calendar);
        settings.event_types.insert("focusTime".to_string());
        settings.rsvp_statuses.insert("declined".to_string());
        preferences
            .calendar_settings
            .insert(calendar.to_string(), settings);
        preferences
    }

    #[test]
    fn a_refused_snooze_preserves_the_entire_decision() {
        let event = parsed_event();
        let meeting = Scheduler::meeting_for_event(&event);
        let prefs = permissive_preferences(&event.calendar);
        for action in [
            RestoredAction::Dismiss,
            RestoredAction::Acknowledge,
            RestoredAction::Mute,
        ] {
            let mut scheduler = Scheduler::default();
            scheduler.reconcile_events(from_ref(&event), event.start - 60, &prefs);
            scheduler.restore_scoped(&meeting, action, &event);
            let before = serde_json::to_value(&scheduler).unwrap();
            scheduler.snooze(&meeting, event.start - 30);
            assert_eq!(
                serde_json::to_value(&scheduler).unwrap(),
                before,
                "{action:?}"
            );
        }
    }

    #[test]
    fn a_restored_decision_re_alerts_on_every_material_context_change() {
        let base = parsed_event();
        let now = base.start - 10;
        let preferences = permissive_preferences(&base.calendar);
        let meeting = Scheduler::meeting_for_event(&base);
        for action in [RestoredAction::Dismiss, RestoredAction::Acknowledge] {
            for change in CONTEXT_CHANGES {
                let mut changed = base.clone();
                change_context(&mut changed, change);
                let changed_meeting = Scheduler::meeting_for_event(&changed);
                assert_eq!(
                    fingerprint(&meeting),
                    fingerprint(&changed_meeting),
                    "{change:?} must be invisible to the Meeting fingerprint"
                );

                let mut scheduler = Scheduler::default();
                scheduler.reconcile_events(from_ref(&base), now, &preferences);
                scheduler.restore_scoped(&meeting, action, &base);
                assert!(
                    scheduler.due(now).is_empty(),
                    "{action:?} restores the suppression"
                );

                // A restart must not lose the verified context.
                let snapshot = serde_json::to_string(&scheduler).expect("scheduler serializes");
                let mut restored: Scheduler =
                    serde_json::from_str(&snapshot).expect("scheduler deserializes");
                restored.reconcile_events(from_ref(&changed), now, &preferences);

                assert_eq!(
                    restored.due(now),
                    vec![changed_meeting],
                    "{action:?} must re-alert when {change:?} changes"
                );
            }
        }
    }

    #[test]
    fn a_material_context_change_keeps_a_restored_mute_and_snooze() {
        let base = parsed_event();
        // A restored snooze is clamped to the danger point, so evaluate before
        // it and after the lead time, where only the decision holds it back.
        let now = base.start - 60;
        let preferences = permissive_preferences(&base.calendar);
        let meeting = Scheduler::meeting_for_event(&base);
        for action in [
            RestoredAction::Mute,
            RestoredAction::Snooze(base.start - 30),
        ] {
            let mut changed = base.clone();
            change_context(&mut changed, ContextChange::Room);
            let mut scheduler = Scheduler::default();
            scheduler.reconcile_events(from_ref(&base), now, &preferences);
            scheduler.restore_scoped(&meeting, action, &base);

            scheduler.reconcile_events(from_ref(&changed), now, &preferences);

            assert!(
                scheduler.due(now).is_empty(),
                "{action:?} holds through a context change"
            );
        }
    }

    #[test]
    fn an_unrelated_change_keeps_a_restored_dismissal() {
        let base = parsed_event();
        let now = base.start - 10;
        let preferences = permissive_preferences(&base.calendar);
        let meeting = Scheduler::meeting_for_event(&base);
        let mut changed = base.clone();
        changed.updated_at = base.updated_at.map(|updated| updated + 600);
        changed.description = Some("Synthetic note without a link".to_string());
        let mut scheduler = Scheduler::default();
        scheduler.reconcile_events(from_ref(&base), now, &preferences);
        scheduler.restore_scoped(&meeting, RestoredAction::Dismiss, &base);

        scheduler.reconcile_events(from_ref(&changed), now, &preferences);

        assert!(
            scheduler.due(now).is_empty(),
            "a note or an update stamp is not material"
        );
    }

    #[test]
    fn a_snapshot_without_the_material_context_still_loads() {
        let legacy = r#"{"states":{"k":{"suppression":{"decision":"muted"},"event_end":2400}},
            "last_tick":1,"woke_at":null}"#;
        let scheduler: Scheduler = serde_json::from_str(legacy).expect("older snapshot loads");
        let state = scheduler.states.get("k").expect("state survives");
        assert_eq!(state.suppression, Suppression::Muted);
        assert_eq!(state.material, None, "an absent context stays unknown");
    }

    #[test]
    fn scheduler_is_serializable_for_persistence() {
        fn bound<T: Serialize + for<'de> Deserialize<'de>>() {}
        bound::<Scheduler>();
    }

    #[test]
    fn a_join_acknowledgement_suppresses_the_reminder() {
        let mut scheduler = Scheduler::default();
        let event = meeting("joined", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(from_ref(&event), BASE, 120);
        assert_eq!(scheduler.due(BASE + 480), vec![event.clone()]);

        scheduler.acknowledge(&event);

        assert!(scheduler.due(BASE + 480).is_empty());
        scheduler.reconcile(from_ref(&event), BASE + 600, 120);
        assert!(scheduler.due(BASE + 600).is_empty());
    }

    #[test]
    fn an_acknowledgement_is_per_account() {
        let mut scheduler = Scheduler::default();
        let first = meeting("shared", "one", "primary", BASE + 600, BASE + 2_400);
        let second = meeting("shared", "two", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(&[first.clone(), second.clone()], BASE, 120);

        scheduler.acknowledge(&first);

        assert_eq!(keys(&scheduler.due(BASE + 480)), keys(&[second]));
    }

    #[test]
    fn acknowledging_a_copy_suppresses_the_reminder() {
        let mut scheduler = Scheduler::default();
        let first = meeting("copy", "account", "primary", BASE + 600, BASE + 2_400);
        let second = meeting("copy", "account", "secondary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(&[first.clone(), second.clone()], BASE, 120);

        scheduler.acknowledge(&first);
        scheduler.reconcile(&[first, second], BASE + 480, 120);

        assert!(scheduler.due(BASE + 480).is_empty());
    }

    #[test]
    fn a_material_change_returns_an_acknowledged_meeting() {
        let mut scheduler = Scheduler::default();
        let event = meeting("revised", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(from_ref(&event), BASE, 120);
        scheduler.acknowledge(&event);
        assert!(scheduler.due(BASE + 480).is_empty());

        let retimed = Meeting {
            start: BASE + 720,
            end: BASE + 2_520,
            ..event
        };
        scheduler.reconcile(from_ref(&retimed), BASE + 480, 120);

        assert_eq!(scheduler.due(BASE + 600), vec![retimed]);
    }

    #[test]
    fn clearing_an_acknowledgement_restores_the_reminder_without_reconcile() {
        let mut scheduler = Scheduler::default();
        let event = meeting("again", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(from_ref(&event), BASE, 120);
        scheduler.acknowledge(&event);
        assert!(scheduler.due(BASE + 480).is_empty());

        scheduler.clear_acknowledgement(&event);

        assert_eq!(scheduler.due(BASE + 480), vec![event]);
    }

    #[test]
    fn an_acknowledgement_expires_with_the_meeting() {
        let mut scheduler = Scheduler::default();
        let event = meeting("expiring", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(from_ref(&event), BASE, 120);
        scheduler.acknowledge(&event);

        scheduler.reconcile(&[], BASE + 1_000, 120);
        assert_eq!(
            scheduler.states.len(),
            1,
            "an unexpired acknowledgement is kept"
        );

        scheduler.reconcile(&[], BASE + 2_400, 120);
        assert_eq!(scheduler.states.len(), 0, "the acknowledgement expired");
    }

    #[test]
    fn a_muted_meeting_never_alerts_again() {
        let mut scheduler = Scheduler::default();
        let event = meeting("muted", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(from_ref(&event), BASE, 120);

        scheduler.mute(&event);

        assert!(scheduler.due(BASE + 480).is_empty());
        let retitled = Meeting {
            title: "Synthetic revised title".to_string(),
            ..event
        };
        scheduler.reconcile(from_ref(&retitled), BASE + 600, 120);
        assert!(
            scheduler.due(BASE + 600).is_empty(),
            "a mute has no fingerprint to break"
        );
    }

    #[test]
    fn muting_a_copy_suppresses_the_reminder() {
        let mut scheduler = Scheduler::default();
        let first = meeting("muted-copy", "account", "primary", BASE + 600, BASE + 2_400);
        let second = meeting(
            "muted-copy",
            "account",
            "secondary",
            BASE + 600,
            BASE + 2_400,
        );
        scheduler.reconcile(&[first.clone(), second.clone()], BASE, 120);

        scheduler.mute(&first);
        scheduler.reconcile(&[first, second], BASE + 480, 120);

        assert!(scheduler.due(BASE + 480).is_empty());
    }

    #[test]
    fn mute_leaves_other_meetings_alone() {
        let mut scheduler = Scheduler::default();
        let muted = meeting("quiet", "account", "primary", BASE + 600, BASE + 2_400);
        let other = meeting("loud", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(&[muted.clone(), other.clone()], BASE, 120);

        scheduler.mute(&muted);

        assert_eq!(scheduler.due(BASE + 480), vec![other]);
    }

    #[test]
    fn acknowledgement_and_mute_survive_serialization() {
        let mut scheduler = Scheduler::default();
        let joined = meeting("joined", "account", "primary", BASE + 600, BASE + 2_400);
        let muted = meeting("muted", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(&[joined.clone(), muted.clone()], BASE, 120);
        scheduler.acknowledge(&joined);
        scheduler.mute(&muted);

        let snapshot = serde_json::to_string(&scheduler).expect("scheduler serializes");
        let mut restored: Scheduler =
            serde_json::from_str(&snapshot).expect("scheduler deserializes");
        restored.reconcile(&[joined, muted], BASE + 480, 120);

        assert!(restored.due(BASE + 480).is_empty());
    }

    #[test]
    fn next_action_skips_acknowledged_and_muted_reminders() {
        let mut scheduler = Scheduler::default();
        let joined = meeting("joined", "account", "primary", BASE + 600, BASE + 2_400);
        let plain = meeting("plain", "account", "primary", BASE + 900, BASE + 2_700);
        scheduler.reconcile(&[joined.clone(), plain.clone()], BASE, 120);
        scheduler.acknowledge(&joined);

        assert_eq!(scheduler.next_action_at(BASE), Some(BASE + 780));

        scheduler.mute(&plain);
        assert_eq!(scheduler.next_action_at(BASE), None);
    }

    #[test]
    fn a_snooze_cannot_be_restored_by_a_later_dismissal() {
        let mut scheduler = Scheduler::default();
        let event = meeting("settled", "account", "primary", BASE + 600, BASE + 2_400);
        let revised = Meeting {
            title: "Synthetic revised title".to_string(),
            ..event.clone()
        };
        scheduler.reconcile(from_ref(&event), BASE, 120);
        scheduler.snooze(&event, BASE + 300);
        scheduler.dismiss(&event);

        scheduler.reconcile(from_ref(&revised), BASE + 350, 120);

        assert!(
            scheduler.due(BASE + 350).is_empty(),
            "the dismissal replaced the snooze, so a change re-alerts at the lead time"
        );
        assert_eq!(scheduler.due(BASE + 480), vec![revised]);
    }

    #[test]
    fn a_snooze_cannot_be_restored_by_a_later_join() {
        let mut scheduler = Scheduler::default();
        let event = meeting(
            "joined-snooze",
            "account",
            "primary",
            BASE + 600,
            BASE + 2_400,
        );
        scheduler.reconcile(from_ref(&event), BASE, 120);
        scheduler.snooze(&event, BASE + 300);
        scheduler.acknowledge(&event);

        scheduler.clear_acknowledgement(&event);

        assert!(
            scheduler.due(BASE + 350).is_empty(),
            "the join replaced the snooze, so alert-again uses the lead time"
        );
        assert_eq!(scheduler.due(BASE + 480), vec![event]);
    }

    #[test]
    fn a_persisted_state_cannot_hold_two_decisions() {
        let legacy = r#"{"states":{"k":{"event_end":2400,
            "snoozed_until":300,
            "dismissed_fingerprint":"deadbeef",
            "acknowledged":{"fingerprint":"deadbeef","event_end":9999},
            "muted_until_event_end":true}},
            "last_tick":1,"woke_at":null}"#;
        for invalid in [
            legacy,
            r#"{"states":{"k":{"event_end":2400,"snoozed_until":300}}}"#,
            r#"{"states":{"k":{"event_end":2400,"suppression":{"decision":"muted"},"snoozed_until":300}}}"#,
            r#"{"states":{"k":{"suppression":{"decision":"muted"}}}}"#,
            r#"{"state":{}}"#,
        ] {
            assert!(
                serde_json::from_str::<Scheduler>(invalid).is_err(),
                "{invalid}"
            );
        }

        let unknown = r#"{"states":{"k":{"event_end":2400,
            "suppression":{"decision":"teleported"}}}}"#;
        assert!(
            serde_json::from_str::<Scheduler>(unknown).is_err(),
            "an unknown decision fails loudly instead of suppressing by accident"
        );

        let mut scheduler = Scheduler::default();
        let event = meeting("shape", "account", "primary", BASE + 600, BASE + 2_400);
        scheduler.reconcile(from_ref(&event), BASE, 120);
        scheduler.acknowledge(&event);
        let snapshot = serde_json::to_string(&scheduler).expect("scheduler serializes");
        assert!(snapshot.contains(r#""decision":"acknowledged""#));
        for legacy_key in [
            "snoozed_until",
            "dismissed_fingerprint",
            "muted_until_event_end",
        ] {
            assert!(
                !snapshot.contains(legacy_key),
                "the persisted shape still carries {legacy_key}"
            );
        }
    }

    /// One reminder action, as the alert surfaces offer it.
    #[derive(Clone, Copy, Debug)]
    enum Step {
        Snooze,
        Acknowledge,
        Clear,
        Dismiss,
        Mute,
    }

    const STEPS: [Step; 5] = [
        Step::Snooze,
        Step::Acknowledge,
        Step::Clear,
        Step::Dismiss,
        Step::Mute,
    ];

    /// The one decision that may hold for an occurrence.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Branch {
        None,
        Snoozed(i64),
        Acknowledged,
        Dismissed,
        Muted,
    }

    /// A snooze deadline that is ahead of the action, behind the normal fire
    /// time and short of the danger point.
    const SNOOZE_AT: i64 = BASE + 300;
    const FIRE_AT: i64 = BASE + 480;
    const DANGER_AT: i64 = BASE + 590;

    fn perform(scheduler: &mut Scheduler, meeting: &Meeting, step: Step) {
        match step {
            Step::Snooze => scheduler.snooze(meeting, SNOOZE_AT),
            Step::Acknowledge => scheduler.acknowledge(meeting),
            Step::Clear => scheduler.clear_acknowledgement(meeting),
            Step::Dismiss => scheduler.dismiss(meeting),
            Step::Mute => scheduler.mute(meeting),
        }
    }

    /// The decision table: a higher decision refuses a lower action, and mute
    /// always wins because it is the only decision that survives a change.
    fn transition(branch: Branch, step: Step) -> Branch {
        use Branch::{Acknowledged, Dismissed, Muted, None, Snoozed};
        use Step::{Acknowledge, Clear, Dismiss, Mute, Snooze};
        match (branch, step) {
            (Muted, _) => Muted,
            (Dismissed, Mute) => Muted,
            (Dismissed, _) => Dismissed,
            (Acknowledged, Mute) => Muted,
            (Acknowledged, Dismiss) => Dismissed,
            (Acknowledged, Clear) => None,
            (Acknowledged, _) => Acknowledged,
            (Snoozed(_), Mute) => Muted,
            (Snoozed(_), Dismiss) => Dismissed,
            (Snoozed(_), Clear) => branch,
            (Snoozed(_), Acknowledge) => Acknowledged,
            (Snoozed(_), Snooze) => Snoozed(SNOOZE_AT),
            (None, Mute) => Muted,
            (None, Dismiss) => Dismissed,
            (None, Clear) => None,
            (None, Acknowledge) => Acknowledged,
            (None, Snooze) => Snoozed(SNOOZE_AT),
        }
    }

    /// A material change retires a join or a dismissal; a snooze and a mute hold.
    fn after_change(branch: Branch) -> Branch {
        match branch {
            Branch::Acknowledged | Branch::Dismissed => Branch::None,
            other => other,
        }
    }

    fn expected_due(branch: Branch, now: i64) -> bool {
        match branch {
            Branch::None => FIRE_AT <= now,
            Branch::Snoozed(until) => until.min(DANGER_AT) <= now,
            Branch::Acknowledged | Branch::Dismissed | Branch::Muted => false,
        }
    }

    fn sequences() -> Vec<Vec<Step>> {
        let mut all = Vec::new();
        for first in STEPS {
            all.push(vec![first]);
        }
        for first in STEPS {
            for second in STEPS {
                all.push(vec![first, second]);
            }
        }
        for first in STEPS {
            for second in STEPS {
                for third in STEPS {
                    all.push(vec![first, second, third]);
                }
            }
        }
        all
    }

    #[test]
    fn every_action_sequence_leaves_one_live_decision() {
        let original = meeting("matrix", "account", "primary", BASE + 600, BASE + 2_400);
        let revised = Meeting {
            title: "Synthetic revised title".to_string(),
            ..original.clone()
        };
        for sequence in sequences() {
            for changed in [false, true] {
                for now in [BASE + 350, FIRE_AT, DANGER_AT] {
                    let mut scheduler = Scheduler::default();
                    scheduler.reconcile(from_ref(&original), BASE + 100, 120);
                    let mut branch = Branch::None;
                    for step in &sequence {
                        perform(&mut scheduler, &original, *step);
                        branch = transition(branch, *step);
                    }
                    let target = if changed { &revised } else { &original };
                    scheduler.reconcile(from_ref(target), now, 120);
                    if changed {
                        branch = after_change(branch);
                    }
                    assert_eq!(
                        !scheduler.due(now).is_empty(),
                        expected_due(branch, now),
                        "sequence {sequence:?}, changed {changed}, now +{}, branch {branch:?}",
                        now - BASE
                    );
                }
            }
        }
    }
}

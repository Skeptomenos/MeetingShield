use shield_engine::{import, Preferences, Scheduler};

const NOW: i64 = 1_768_467_600;
const ACTIONS: &[u8] = include_bytes!("fixtures/scoped-actions.json");

#[test]
fn legacy_actions_are_retained_without_affecting_a_scoped_meeting() {
    let result = shield_engine::migration::preview(
        include_bytes!("fixtures/import/swift-event-cache.json"),
        include_bytes!("fixtures/import/swift-reminder-state.json"),
        NOW,
        &Preferences::default(),
    )
    .unwrap();
    let legacy = result
        .actions
        .iter()
        .find(|action| action.record.is_legacy())
        .unwrap();
    assert_eq!(legacy.outcome, shield_engine::migration::Outcome::Unscoped);
    assert!(legacy.record.dismissed_fingerprint.is_some());
    assert!(legacy.record.legacy_observed_source.is_some());
}

#[test]
fn migration_preserves_the_display_catalog_alongside_schedulable_events() {
    let bytes = include_bytes!("fixtures/display/swift-cache.json");
    let result =
        shield_engine::migration::preview(bytes, b"[]", NOW, &Preferences::default()).unwrap();
    assert_eq!(
        result.display,
        shield_engine::display::display(bytes).unwrap()
    );
    assert_eq!(result.events.len(), result.display.events.len());
    assert!(result.display.calendars().any(|calendar| {
        calendar.color_hex.as_deref() == Some("#1a73e8")
            && calendar.access_role.as_deref() == Some("owner")
    }));
    assert!(result
        .display
        .accounts
        .iter()
        .any(|account| account.coverage.is_some()));
    for (event, label) in result.events.iter().zip(result.display.events) {
        assert_eq!(event.calendar, label.identity.calendar);
        assert_eq!(event.account, label.identity.account);
        assert!(!label.calendar_label().is_empty());
    }
}

#[test]
fn refreshed_google_instances_keep_the_same_fractional_keys_as_the_import() {
    let imported = import::cache(&fractional_cache()).unwrap();
    let mut keys = std::collections::BTreeSet::new();
    for (index, fraction) in ["125", "250"].iter().enumerate() {
        let payload = serde_json::json!({"items":[{
            "id":"evt-standup","iCalUID":"evt-standup@example.invalid",
            "recurringEventId":"series-standup@example.invalid",
            "originalStartTime":{"dateTime":format!("2026-01-15T09:00:00.{fraction}Z")},
            "start":{"dateTime":"2026-01-15T09:00:00Z"},
            "end":{"dateTime":"2026-01-15T09:15:00Z"}
        }]});
        let events = shield_engine::calendar::parse_events(
            &payload.to_string(),
            "synthetic-account-a",
            "synthetic-account-a::primary",
        )
        .unwrap()
        .events;
        let id = Scheduler::meeting_for_event(&events[0]).id;
        assert_eq!(id, Scheduler::meeting_for_event(&imported.events[index]).id);
        assert!(keys.insert(id));
    }
}

#[test]
fn swift_generated_actions_only_suppress_their_verified_occurrence() {
    let preview = shield_engine::migration::preview(
        &fractional_cache(),
        ACTIONS,
        NOW,
        &Preferences::default(),
    )
    .unwrap();
    assert!(preview
        .actions
        .iter()
        .all(|report| report.outcome == shield_engine::migration::Outcome::Applied));
    let scheduler = preview.scheduler;
    assert!(scheduler.due(NOW).is_empty());
    assert_eq!(scheduler.due_with_acknowledgements(NOW, true).len(), 1);
    let mut restarted: Scheduler =
        serde_json::from_slice(&serde_json::to_vec(&scheduler).unwrap()).unwrap();
    restarted.reconcile_events(&preview.events, NOW, &Preferences::default());
    assert!(restarted.due(NOW).is_empty());
    assert_eq!(restarted.due_with_acknowledgements(NOW, true).len(), 1);
    let mut moved = preview.events;
    for event in &mut moved {
        event.meeting_room = Some("Room 5".into());
    }
    restarted.reconcile_events(&moved, NOW, &Preferences::default());
    assert_eq!(restarted.due(NOW).len(), 2);
}

#[test]
fn rejected_records_remain_visible_without_suppressing_either_occurrence() {
    use shield_engine::migration::{preview, Outcome};
    let source: serde_json::Value = serde_json::from_slice(ACTIONS).unwrap();
    for (index, path, value, reason) in [
        (
            0,
            "/occurrenceKey/accountID",
            serde_json::Value::Null,
            Outcome::Unscoped,
        ),
        (
            0,
            "/occurrenceKey/providerID",
            "other".into(),
            Outcome::UnsupportedProvider,
        ),
        (
            0,
            "/occurrenceKey/originalStartDate",
            790160400.375.into(),
            Outcome::MissingOccurrence,
        ),
        (
            0,
            "/dismissedFingerprint/value",
            "invalid".into(),
            Outcome::MaterialMismatch,
        ),
        (
            0,
            "/mutedUntilEventEnd",
            true.into(),
            Outcome::ConflictingActions,
        ),
        (
            1,
            "/acknowledgement/eventEnd",
            790161300.125.into(),
            Outcome::EndMismatch,
        ),
        (
            1,
            "/acknowledgement/fingerprint/value",
            "invalid".into(),
            Outcome::MaterialMismatch,
        ),
    ] {
        let mut record = source[index].clone();
        *record.pointer_mut(path).unwrap() = value;
        let data = serde_json::to_vec(&[record]).unwrap();
        let result = preview(&fractional_cache(), &data, NOW, &Preferences::default()).unwrap();
        assert_eq!(result.actions.len(), 1);
        assert_eq!(result.actions[0].outcome, reason, "{path}");
        assert_eq!(
            result.actions[0].record,
            import::reminders(&data).unwrap().records[0]
        );
        assert_eq!(result.scheduler.due(NOW).len(), 2);
    }
}

fn fractional_cache() -> Vec<u8> {
    let mut cache: serde_json::Value =
        serde_json::from_slice(include_bytes!("fixtures/import/swift-event-cache.json")).unwrap();
    let mut first = cache["events"][0].clone();
    first["originalStartDate"] = 790160400.125.into();
    let mut second = first.clone();
    second["originalStartDate"] = 790160400.25.into();
    cache["events"] = serde_json::json!([first, second]);
    serde_json::to_vec(&cache).unwrap()
}

#[test]
fn two_fractional_origins_in_one_second_schedule_independently() {
    let events = import::cache(&fractional_cache()).unwrap().events;
    let mut scheduler = Scheduler::default();
    scheduler.reconcile_events(&events, NOW, &Preferences::default());
    assert_eq!(scheduler.due(NOW).len(), 2);
}

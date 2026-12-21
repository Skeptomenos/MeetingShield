use shield_engine::{Meeting, Scheduler};

#[test]
fn import_preview_scopes_actions_before_converting_to_calendar_copy_ids() {
    let bytes = include_bytes!("fixtures/import/swift-reminder-state.json");
    let records = shield_engine::import::reminders(bytes).unwrap();
    let cache =
        shield_engine::import::cache(include_bytes!("fixtures/import/swift-event-cache.json"))
            .unwrap();
    let mut event = cache
        .events
        .iter()
        .find(|e| e.id == "evt-standup")
        .unwrap()
        .clone();
    // A rescheduled occurrence keeps its original Google start. The synthetic
    // snooze now ends inside the lead window, before the danger point.
    let now = 1_768_468_150;
    event.start = now + 90;
    event.end = now + 900;
    event.ical_uid = Some("copy@example.invalid".into());
    let mut muted = event.clone();
    muted.id = "evt-focus".into();
    muted.calendar = "synthetic-account-a::secondary".into();
    muted.ical_uid = None;
    muted.original_start = None;
    let mut other = event.clone();
    other.account = "synthetic-account-b".into();
    other.calendar = "synthetic-account-b::primary".into();
    let prefs = shield_engine::Preferences::default();
    let events = [event, muted, other];
    let preview = records.preview_scheduler(&events, now, &prefs);
    let unaffected = Scheduler::meeting_for_event(&events[2]);
    assert_eq!(preview.due(now), [unaffected]);
    let mut restored: Scheduler =
        serde_json::from_slice(&serde_json::to_vec(&preview).unwrap()).unwrap();
    restored.reconcile_events(&events, now + 50, &prefs);
    let due = restored.due(now + 50);
    // Both verified copies are now due; present the group exactly once.
    assert_eq!(due.len(), 1);
    assert!(
        due[0] == Scheduler::meeting_for_event(&events[0])
            || due[0] == Scheduler::meeting_for_event(&events[2])
    );
    assert!(!due.contains(&Scheduler::meeting_for_event(&events[1])));
    // Remove the other copy to observe the scoped snooze expiring independently.
    restored.reconcile_events(&events[..2], now + 50, &prefs);
    assert_eq!(
        restored.due(now + 50),
        [Scheduler::meeting_for_event(&events[0])]
    );
    assert_eq!(records, shield_engine::import::reminders(bytes).unwrap());
}

#[test]
fn swift_rules_control_individual_meetings_on_the_same_calendar() {
    let payload = r#"{"items":[{"id":"a","summary":"Design review",
        "start":{"dateTime":"2026-01-01T10:00:00Z"},
        "end":{"dateTime":"2026-01-01T11:00:00Z"}}]}"#;
    let mut events = shield_engine::calendar::parse_events(payload, "one", "primary")
        .unwrap()
        .events;
    let mut review = events[0].clone();
    review.id = "b".into();
    review.title = "Other review".into();
    let mut ordinary = review.clone();
    ordinary.id = "c".into();
    ordinary.title = "Planning".into();
    events.extend([review, ordinary]);
    let start = events[0].start;
    let mut prefs = shield_engine::Preferences::default();
    prefs.rules = serde_json::from_str(include_str!("fixtures/rules.json")).unwrap();
    let mut scheduler = Scheduler::default();
    scheduler.reconcile_events(&events, start - 300, &prefs);
    let early = scheduler.due(start - 300);
    assert_eq!(early, [events[0].to_meeting()]);
    assert_eq!(scheduler.due(start).len(), 2);
    scheduler.acknowledge(&early[0]);
    scheduler.mute(&events[2].to_meeting());
    let bytes = serde_json::to_vec(&scheduler).unwrap();
    let mut restored: Scheduler = serde_json::from_slice(&bytes).unwrap();
    restored.reconcile_events(&events, start, &prefs);
    assert_eq!(restored.due_with_acknowledgements(start, true), early);
    assert!(restored.due(start).is_empty());
    restored.clear_acknowledgement(&early[0]);
    assert_eq!(restored.due(start), early);
    let suppress = prefs.rules[1].clone();
    shield_engine::rules::prepend_calendar_rules(
        &mut prefs.rules,
        &events[0].calendar,
        &[suppress],
    );
    assert!(!shield_engine::rules::evaluate(&events[0], &prefs).enabled);
    events[0].calendar = "one::secondary".into();
    assert!(shield_engine::rules::evaluate(&events[0], &prefs).enabled);
}

#[test]
fn calendar_settings_apply_before_grouping_and_group_snooze_survives_refresh() {
    let payload = r#"{"items":[{"id":"a","iCalUID":"test@example.invalid",
        "start":{"dateTime":"2026-01-01T10:00:00Z"},
        "end":{"dateTime":"2026-01-01T11:00:00Z"}}]}"#;
    let mut events = shield_engine::calendar::parse_events(payload, "one", "primary")
        .unwrap()
        .events;
    let mut other = events[0].clone();
    other.id = "b".into();
    other.calendar = "one::secondary".into();
    let now = other.start - 200;
    let mut prefs = shield_engine::Preferences::default();
    let mut settings = prefs.calendar_preference(&other.calendar);
    settings.lead_time_override = Some(300);
    prefs
        .calendar_settings
        .insert(other.calendar.clone(), settings);
    events.push(other);
    let mut scheduler = Scheduler::default();
    scheduler.reconcile_events(&events, now, &prefs);
    let due = scheduler.due(now);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].calendar, "one::secondary");
    scheduler.snooze(&due[0], now + 150);
    scheduler.reconcile_events(&events, now + 100, &prefs);
    assert!(scheduler.due(now + 100).is_empty());
    assert_eq!(scheduler.due(now + 150).len(), 1);
    events[0].busy = shield_engine::calendar::Busy::Free;
    events[1].rsvp = shield_engine::calendar::Rsvp::Declined;
    scheduler.reconcile_events(&events, now + 150, &prefs);
    assert!(scheduler.due(now + 150).is_empty());
}

#[test]
fn restart_then_wake_keeps_the_other_accounts_reminder() {
    let first = Meeting {
        id: "shared-id".into(),
        account: "one".into(),
        calendar: "primary".into(),
        title: "Synthetic meeting".into(),
        start: 1_000,
        end: 1_600,
        join_url: None,
    };
    let second = Meeting {
        account: "two".into(),
        ..first.clone()
    };
    let meetings = [first, second];
    let mut scheduler = Scheduler::default();
    scheduler.reconcile(&meetings, 800, 120);
    assert!(scheduler.due(879).is_empty());
    assert_eq!(scheduler.due(880).len(), 2);
    scheduler.dismiss(&meetings[0]);
    scheduler.snooze(&meetings[1], 950);
    let snapshot = serde_json::to_string(&scheduler).unwrap();
    let mut restored: Scheduler = serde_json::from_str(&snapshot).unwrap();
    restored.reconcile(&meetings, 940, 120);
    assert!(restored.due(940).is_empty());
    restored.reconcile(&meetings, 1_005, 120);
    assert_eq!(restored.due(1_005), meetings[1..]);
    restored.reconcile(&meetings, 1_601, 120);
    assert!(restored.due(1_601).is_empty());
}

use super::*;
use crate::Preferences;

const NOW: i64 = 1_800_000_000;

fn assert_rejected_dates_preserve_snapshot(item: &str) {
    struct Dates<'a>(&'a str);
    impl Transport for Dates<'_> {
        fn get(&mut self, request: &Request) -> Result<String, Failure> {
            if request.url.path().ends_with("/calendarList") {
                return Synthetic::default().get(request);
            }
            Ok(format!(r#"{{"items":[{}]}}"#, self.0))
        }
    }
    let mut coordinator = Coordinator::default();
    let accounts = &accounts()[..1];
    let prefs = Preferences::default();
    let first = coordinator.request(accounts, &prefs, NOW).unwrap().unwrap();
    let initial = coordinator.finish(first.run(&mut Synthetic::default()), NOW);
    assert_eq!(initial.disposition, Disposition::Applied);
    let saved = coordinator.cache().clone();
    assert_eq!(saved.get("one").unwrap().events.len(), 1);
    let next = coordinator
        .request(accounts, &prefs, NOW + 60)
        .unwrap()
        .unwrap();
    let completion = coordinator.finish(next.run(&mut Dates(item)), NOW + 60);
    assert_eq!(completion.disposition, Disposition::Applied);
    let view = coordinator.view(NOW + 60);
    assert_eq!(
        view.accounts["one"].failure,
        Some(Failure::CalendarData {
            events: true,
            reason: CalendarFailure::Date,
        })
    );
    assert_eq!(view.accounts["one"].fetched_at, Some(NOW));
    assert_eq!(coordinator.cache(), &saved);
    assert_eq!(view.events.len(), 1);
}

#[test]
fn ambiguous_recurrence_origin_preserves_snapshot() {
    assert_rejected_dates_preserve_snapshot(
        r#"{
        "id":"instance","recurringEventId":"series",
        "originalStartTime":{"dateTime":"2026-10-25T02:30:00","timeZone":"Europe/Berlin"},
        "start":{"dateTime":"2026-10-25T10:00:00Z"},"end":{"dateTime":"2026-10-25T11:00:00Z"}
    }"#,
    );
}

#[test]
fn reversed_cross_zone_interval_preserves_snapshot() {
    assert_rejected_dates_preserve_snapshot(
        r#"{
        "id":"crosszone",
        "start":{"dateTime":"2026-10-25T10:00:00","timeZone":"Europe/Berlin"},
        "end":{"dateTime":"2026-10-25T10:30:00","timeZone":"Asia/Kolkata"}
    }"#,
    );
}

#[test]
fn an_empty_catalogue_cannot_certify_coverage_or_erase_a_prior_fetch() {
    struct Empty;
    impl Transport for Empty {
        fn get(&mut self, _: &Request) -> Result<String, Failure> {
            Ok(r#"{"items":[]}"#.into())
        }
    }
    let mut coordinator = Coordinator::default();
    let accounts = &accounts()[..1];
    for (offset, transport) in [
        (0, &mut Empty as &mut dyn Transport),
        (1, &mut Synthetic::default()),
        (2, &mut Empty),
    ] {
        let now = NOW + offset;
        let job = coordinator
            .request(accounts, &Preferences::default(), now)
            .unwrap()
            .unwrap();
        assert_eq!(
            coordinator.finish(job.run(transport), now).disposition,
            Disposition::Applied
        );
        let view = coordinator.view(now);
        assert_eq!(view.degraded(), offset != 1);
        assert_eq!(view.events.len(), usize::from(offset > 0));
        assert_eq!(
            view.accounts["one"].fetched_at,
            (offset > 0).then_some(NOW + 1)
        );
    }
}

struct Expanded {
    reverse: bool,
    role: &'static str,
    fail_on: &'static str,
}

impl Transport for Expanded {
    fn get(&mut self, request: &Request) -> Result<String, Failure> {
        let path = request.url.path();
        if path.ends_with("/calendarList") {
            let mut rows = vec![
                serde_json::json!({"id":"primary","summary":"Primary","selected":true,"accessRole":self.role}),
                serde_json::json!({"id":"new","summary":"New","selected":true,"accessRole":"reader"}),
            ];
            if self.reverse {
                rows.reverse();
            }
            return Ok(serde_json::json!({"items":rows}).to_string());
        }
        if path.contains(self.fail_on) {
            return Err(Failure::Offline);
        }
        Ok(r#"{"items":[]}"#.into())
    }
}

fn expanded_view(prefs: &Preferences, transport: &mut Expanded) -> Coordinator {
    let mut coordinator = Coordinator::default();
    let accounts = &accounts()[..1];
    let initial = coordinator
        .request(accounts, &Preferences::default(), NOW)
        .unwrap()
        .unwrap();
    assert_eq!(
        coordinator
            .finish(initial.run(&mut Synthetic::default()), NOW)
            .disposition,
        Disposition::Applied
    );
    assert_eq!(coordinator.view(NOW).events.len(), 1);
    let next = coordinator
        .request(accounts, prefs, NOW + 1)
        .unwrap()
        .unwrap();
    assert_eq!(
        coordinator.finish(next.run(transport), NOW + 1).disposition,
        Disposition::Applied
    );
    coordinator
}

#[test]
fn expanded_catalog_with_failed_event_fetch_keeps_covered_reminders_due() {
    for reverse in [false, true] {
        for fail_on in ["/new/", "/primary/"] {
            for explicit in [false, true] {
                let mut prefs = Preferences::default();
                if explicit {
                    prefs.select_calendars(["one::primary".into(), "one::new".into()]);
                }
                let coordinator = expanded_view(
                    &prefs,
                    &mut Expanded {
                        reverse,
                        role: "reader",
                        fail_on,
                    },
                );
                let snapshot = coordinator.cache().get("one").unwrap();
                assert_eq!(snapshot.events.len(), 1);
                let view = coordinator.view(NOW + 1);
                assert!(view.degraded());
                assert_eq!(view.accounts["one"].failure, Some(Failure::Offline));
                assert!(!view.accounts["one"].coverage_complete);
                assert_eq!(view.accounts["one"].fetched_at, Some(NOW));
                assert_eq!(view.events.len(), 1);
                assert_eq!(view.events[0].calendar, "one::primary");
                let mut scheduler = crate::Scheduler::default();
                scheduler.reconcile_events(&view.events, NOW + 1, &prefs);
                assert_eq!(scheduler.due(NOW + 1).len(), 1);
                assert_eq!(
                    coordinator.view(NOW + 300).accounts["one"].health,
                    Health::Stale
                );
                assert!(coordinator.view(snapshot.window.end).events.is_empty());
            }
        }
    }
}

#[test]
fn expanded_catalog_must_not_restore_deselected_or_revoked_detail() {
    for (role, deselect) in [("reader", true), ("none", false), ("freeBusyReader", false)] {
        let mut prefs = Preferences::default();
        if deselect {
            prefs.select_calendars(["one::new".into()]);
        }
        let coordinator = expanded_view(
            &prefs,
            &mut Expanded {
                reverse: true,
                role,
                fail_on: "/new/",
            },
        );
        assert!(coordinator.view(NOW + 1).events.is_empty(), "{role}");
        assert!(coordinator.view(NOW + 1).degraded());
        let mut restarted = Coordinator::new(coordinator.cache().clone());
        let _pending = restarted
            .request(&accounts()[..1], &prefs, NOW + 2)
            .unwrap();
        assert!(restarted.view(NOW + 2).events.is_empty(), "{role} restart");
        assert!(!restarted.view(NOW + 2).accounts["one"].coverage_complete);
    }
}

#[test]
fn held_refresh_ages_and_trailing_window_starts_at_dispatch() {
    let mut coordinator = Coordinator::default();
    let mut transport = Synthetic::default();
    let prefs = Preferences::default();
    let first = coordinator
        .request(&accounts(), &prefs, NOW)
        .unwrap()
        .unwrap();
    assert_eq!(
        coordinator
            .finish(first.run(&mut transport), NOW)
            .disposition,
        Disposition::Applied
    );
    let held = coordinator
        .request(&accounts(), &prefs, NOW + 60)
        .unwrap()
        .unwrap();
    assert!(coordinator
        .request(&accounts(), &prefs, NOW + 120)
        .unwrap()
        .is_none());
    for (offset, health) in [
        (299, Health::Fresh),
        (300, Health::Stale),
        (86_401, Health::Expired),
    ] {
        assert_eq!(
            coordinator.view(NOW + offset).accounts["one"].health,
            health
        );
    }
    let now = NOW + 86_402;
    let done = coordinator.finish(held.run(&mut transport), now);
    assert_eq!(
        done.next.unwrap().window,
        timing::protective_window(now, &prefs.visibility_window).unwrap()
    );
    assert_eq!(coordinator.next_refresh_at(), Some(now + 60));
}

#[test]
fn selected_but_missing_calendar_is_not_reported_healthy() {
    let mut coordinator = Coordinator::default();
    let mut prefs = Preferences::default();
    prefs.select_calendars(["one::missing".into()]);
    let first = coordinator
        .request(&accounts(), &prefs, NOW)
        .unwrap()
        .unwrap();
    let response = Completed {
        generation: first.generation,
        window: first.window,
        accounts: accounts()
            .into_iter()
            .map(|a| {
                (
                    a.id,
                    Ok(Fetch {
                        calendars: vec![],
                        events: Ok(vec![]),
                    }),
                )
            })
            .collect(),
    };
    assert_eq!(
        coordinator.finish(response, NOW).disposition,
        Disposition::Applied
    );
    let view = coordinator.view(NOW);
    assert!(view.degraded());
    assert!(!view.accounts["one"].coverage_complete);
}

fn accounts() -> Vec<Account> {
    ["one", "two"]
        .into_iter()
        .map(|name| Account {
            id: name.into(),
            display_name: name.into(),
        })
        .collect()
}

/// A single merged-cache owner needs to read its own document and retire exactly one client.
#[test]
fn one_owner_reads_every_snapshot_and_retires_only_the_named_accounts() {
    let mut coordinator = Coordinator::default();
    let prefs = Preferences::default();
    let first = coordinator
        .request(&accounts(), &prefs, NOW)
        .unwrap()
        .unwrap();
    assert_eq!(
        coordinator
            .finish(first.run(&mut Synthetic::default()), NOW)
            .disposition,
        Disposition::Applied
    );

    // Reading the merged document names each account exactly once, in account order.
    let read: Vec<&String> = coordinator.cache().iter().map(|(id, _)| id).collect();
    assert_eq!(read, vec!["one", "two"]);

    // Retiring one account leaves the other's data and its failure count alone.
    coordinator.retain_accounts(&["two".to_string()].into_iter().collect());
    assert!(coordinator.cache().get("one").is_none());
    let survivor = coordinator
        .cache()
        .get("two")
        .expect("the other client keeps its data");
    assert_eq!(survivor.events.len(), 1);

    // A failure already recorded for a retired account cannot surface later.
    coordinator.retain_accounts(&BTreeSet::new());
    assert!(coordinator.cache().iter().next().is_none());
}

#[derive(Default)]
struct Synthetic {
    fail: Option<String>,
    requests: Vec<String>,
}

impl Transport for Synthetic {
    fn get(&mut self, request: &Request) -> Result<String, Failure> {
        self.requests.push(request.account.clone());
        if self.fail.as_ref() == Some(&request.account) {
            return Err(Failure::Offline);
        }
        if request.url.path().ends_with("/calendarList") {
            return Ok(
                r#"{"items":[{"id":"primary","summary":"Primary","selected":true}]}"#.into(),
            );
        }
        assert!(request.url.path().ends_with("/events"));
        Ok(r#"{"items":[{"id":"meeting","summary":"Synthetic","description":"Synthetic details","start":{"dateTime":"2027-01-15T08:01:00Z"},"end":{"dateTime":"2027-01-15T08:30:00Z"}}]}"#.into())
    }
}

#[test]
fn a_burst_queues_one_followup_and_commits_at_completion() {
    let mut coordinator = Coordinator::default();
    let prefs = Preferences::default();
    let first = coordinator
        .request(&accounts(), &prefs, NOW)
        .unwrap()
        .unwrap();
    for offset in 1..100 {
        assert!(coordinator
            .request(&accounts(), &prefs, NOW + offset)
            .unwrap()
            .is_none());
    }
    let mut transport = Synthetic::default();
    let done = coordinator.finish(first.run(&mut transport), NOW + 100);
    assert_eq!(done.disposition, Disposition::Applied);
    assert_eq!(
        coordinator.cache().get("one").unwrap().fetched_at,
        NOW + 100
    );
    let last = done.next.unwrap();
    let done = coordinator.finish(last.run(&mut transport), NOW + 101);
    assert!(done.next.is_none());
    assert_eq!(transport.requests.len(), 8);
}

#[test]
fn changing_inputs_rejects_the_old_result_even_when_changed_back() {
    let mut coordinator = Coordinator::default();
    let mut prefs = Preferences::default();
    let mut transport = Synthetic::default();
    let first = coordinator
        .request(&accounts(), &prefs, NOW)
        .unwrap()
        .unwrap();
    prefs.select_calendars(["one::primary".into()]);
    coordinator.request(&accounts(), &prefs, NOW).unwrap();
    coordinator
        .request(&accounts(), &Preferences::default(), NOW)
        .unwrap();
    let done = coordinator.finish(first.run(&mut transport), NOW + 5);
    assert_eq!(done.disposition, Disposition::Stale);
    assert!(coordinator.cache().get("two").is_none());
    assert!(done.next.is_some());
}

#[test]
fn failed_accounts_keep_their_own_age_and_successful_accounts_refresh() {
    let prefs = Preferences::default();
    let mut coordinator = Coordinator::default();
    let mut transport = Synthetic::default();
    for offset in [0, 60, 120] {
        let job = coordinator
            .request(&accounts(), &prefs, NOW + offset)
            .unwrap()
            .unwrap();
        assert!(coordinator
            .finish(job.run(&mut transport), NOW + offset)
            .next
            .is_none());
        transport.fail = Some("two".into());
    }
    let view = coordinator.view(NOW + 120);
    assert_eq!(view.events.len(), 2);
    assert!(view.degraded());
    assert_eq!(view.accounts["two"].health, Health::Stale);
    assert_eq!(view.accounts["one"].health, Health::Fresh);
    assert_eq!(coordinator.cache().get("two").unwrap().fetched_at, NOW);
    assert_eq!(
        coordinator.cache().get("one").unwrap().fetched_at,
        NOW + 120
    );
}

#[test]
fn cancelled_or_foreign_completions_cannot_displace_the_active_job() {
    let mut coordinator = Coordinator::default();
    let prefs = Preferences::default();
    let mut transport = Synthetic::default();
    let old = coordinator
        .request(&accounts(), &prefs, NOW)
        .unwrap()
        .unwrap();
    coordinator.cancel();
    let foreign = Coordinator::default()
        .request(&accounts(), &prefs, NOW)
        .unwrap()
        .unwrap();
    let current = coordinator
        .request(&accounts(), &prefs, NOW)
        .unwrap()
        .unwrap();
    for rejected in [old, foreign] {
        let result = coordinator.finish(rejected.run(&mut transport), NOW);
        assert_eq!(result.disposition, Disposition::Stale);
        assert!(result.next.is_none());
        assert!(coordinator.view(NOW).events.is_empty());
    }
    assert_eq!(
        coordinator
            .finish(current.run(&mut transport), NOW)
            .disposition,
        Disposition::Applied
    );
    assert_eq!(coordinator.view(NOW).events.len(), 2);
}

#[test]
fn explicit_empty_and_disabled_accounts_never_fetch_events() {
    let mut coordinator = Coordinator::default();
    let mut prefs = Preferences::default();
    prefs.select_calendars([]);
    prefs.disabled_google_account_ids.insert("two".into());
    let mut transport = Synthetic::default();
    let job = coordinator
        .request(&accounts(), &prefs, NOW)
        .unwrap()
        .unwrap();
    assert_eq!(
        coordinator.finish(job.run(&mut transport), NOW).disposition,
        Disposition::Applied
    );
    assert_eq!(transport.requests, ["one"]);
    assert!(coordinator.view(NOW).events.is_empty());
    assert!(!coordinator.view(NOW).degraded());
    assert!(coordinator.cache().get("two").is_none());
}

#[test]
fn live_rule_inputs_survive_until_disk_persistence() {
    let mut coordinator = Coordinator::default();
    let mut transport = Synthetic::default();
    let job = coordinator
        .request(&accounts(), &Preferences::default(), NOW)
        .unwrap()
        .unwrap();
    assert_eq!(
        coordinator.finish(job.run(&mut transport), NOW).disposition,
        Disposition::Applied
    );
    let view = coordinator.view(NOW);
    assert_eq!(
        view.events[0].description.as_deref(),
        Some("Synthetic details")
    );
    let mut prefs = Preferences::default();
    prefs.select_calendars(["one::primary".into(), "one::missing".into()]);
    let _job = coordinator
        .request(&accounts(), &prefs, NOW)
        .unwrap()
        .unwrap();
    assert!(!coordinator.view(NOW).accounts["one"].coverage_complete);
}

/// A provider that answers every account with one calendar id and one event id,
/// so two accounts really do share both strings. It records who asked for what.
#[derive(Default)]
struct SharedProvider {
    requests: Vec<(String, String)>,
}

impl SharedProvider {
    fn event_requests(&self, account: &str) -> Vec<&str> {
        self.requests
            .iter()
            .filter(|(asked, path)| asked == account && path.ends_with("/events"))
            .map(|(_, path)| path.as_str())
            .collect()
    }
}

impl Transport for SharedProvider {
    fn get(&mut self, request: &Request) -> Result<String, Failure> {
        let path = request.url.path().to_string();
        self.requests.push((request.account.clone(), path.clone()));
        if path.ends_with("/calendarList") {
            return Ok(
                r#"{"items":[{"id":"primary","summary":"Primary","selected":true}]}"#.into(),
            );
        }
        assert!(path.ends_with("/events"), "{path}");
        Ok(r#"{"items":[{"id":"meeting","summary":"Synthetic","description":"Synthetic details","start":{"dateTime":"2027-01-15T08:01:00Z"},"end":{"dateTime":"2027-01-15T08:30:00Z"}}]}"#.into())
    }
}

/// One cache file under its own temporary directory, removed on drop.
struct SharedCacheFile {
    path: std::path::PathBuf,
}

impl SharedCacheFile {
    fn new(label: &str) -> Self {
        let directory = std::env::temp_dir().join(format!(
            "shield-shared-provider-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("temporary directory");
        Self {
            path: directory.join("cache.json"),
        }
    }
}

impl Drop for SharedCacheFile {
    fn drop(&mut self) {
        if let Some(directory) = self.path.parent() {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

fn due_accounts(scheduler: &crate::Scheduler, now: i64) -> BTreeSet<String> {
    scheduler
        .due(now)
        .into_iter()
        .map(|meeting| meeting.account)
        .collect()
}

/// The cross-boundary journey: two accounts that share a provider calendar id and
/// a provider event id must stay separate through the coordinator, the cache file,
/// a scoped deselection and an account removal. The retained sibling keeps
/// scheduling; nothing stale comes back after a restart; an explicit all-off
/// protects nothing without claiming a coverage failure.
#[test]
fn shared_provider_ids_stay_account_scoped_through_restart_and_removal() {
    let file = SharedCacheFile::new("journey");
    let prefs = Preferences::default();
    let mut coordinator = Coordinator::default();
    let mut transport = SharedProvider::default();

    // Both accounts fetch the same provider calendar and event id.
    let job = coordinator
        .request(&accounts(), &prefs, NOW)
        .unwrap()
        .unwrap();
    assert_eq!(
        coordinator.finish(job.run(&mut transport), NOW).disposition,
        Disposition::Applied
    );
    assert_eq!(transport.event_requests("one").len(), 1);
    assert_eq!(transport.event_requests("two").len(), 1);

    let view = coordinator.view(NOW + 1);
    assert_eq!(view.events.len(), 2, "one event per account");
    assert_eq!(
        view.events
            .iter()
            .map(|event| event.occurrence_id())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "google::one::one::primary::meeting::0".to_string(),
            "google::two::two::primary::meeting::0".to_string(),
        ]),
        "one provider event id in two accounts keeps two identities"
    );
    assert_eq!(
        view.calendars
            .iter()
            .map(|calendar| calendar.id.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["one::primary", "two::primary"])
    );
    let mut scheduler = crate::Scheduler::default();
    scheduler.reconcile_events(&view.events, NOW + 1, &prefs);
    assert_eq!(
        due_accounts(&scheduler, NOW + 1),
        BTreeSet::from(["one".to_string(), "two".to_string()]),
        "both siblings schedule their own reminder"
    );

    // A cache save and reload keeps the two copies apart.
    coordinator.save(&file.path).expect("save");
    let loaded = SyncCache::load(&file.path).expect("load");
    assert_ne!(
        loaded.get("one").unwrap().events[0].occurrence_id(),
        loaded.get("two").unwrap().events[0].occurrence_id(),
        "a reload cannot merge two accounts' copies"
    );
    let mut restarted = Coordinator::new(loaded);
    let _held = restarted
        .request(&accounts(), &prefs, NOW + 2)
        .unwrap()
        .unwrap();
    let cached = restarted.view(NOW + 2);
    assert_eq!(cached.events.len(), 2, "a restart shows both cached copies");
    let mut scheduler = crate::Scheduler::default();
    scheduler.reconcile_events(&cached.events, NOW + 2, &prefs);
    assert_eq!(
        due_accounts(&scheduler, NOW + 2),
        BTreeSet::from(["one".to_string(), "two".to_string()]),
        "both cached siblings schedule after a restart"
    );

    // An explicit all-off selection fetches no event detail, schedules nothing
    // and never resurrects a stale event after a restart.
    let mut all_off = Preferences::default();
    all_off.select_calendars([]);
    let mut coordinator = Coordinator::new(SyncCache::load(&file.path).expect("load"));
    let mut transport = SharedProvider::default();
    let job = coordinator
        .request(&accounts(), &all_off, NOW + 3)
        .unwrap()
        .unwrap();
    assert_eq!(
        coordinator
            .finish(job.run(&mut transport), NOW + 3)
            .disposition,
        Disposition::Applied
    );
    assert!(transport.event_requests("one").is_empty());
    assert!(
        transport.event_requests("two").is_empty(),
        "an all-off selection fetches no event detail"
    );
    let view = coordinator.view(NOW + 3);
    assert!(view.events.is_empty());
    assert!(
        !view.degraded(),
        "an explicit all-off is a choice, not a coverage failure"
    );
    let mut scheduler = crate::Scheduler::default();
    scheduler.reconcile_events(&view.events, NOW + 3, &all_off);
    assert!(scheduler.due(NOW + 3).is_empty());
    coordinator.save(&file.path).expect("save");
    let mut restarted = Coordinator::new(SyncCache::load(&file.path).expect("load"));
    let _held = restarted
        .request(&accounts(), &all_off, NOW + 4)
        .unwrap()
        .unwrap();
    assert!(
        restarted.view(NOW + 4).events.is_empty(),
        "an all-off restart never resurrects a stale event"
    );
    assert!(
        !restarted.view(NOW + 4).degraded(),
        "an all-off restart is still a choice, not a coverage failure"
    );

    // Reseed both accounts, then untick only account two's calendar.
    let mut coordinator = Coordinator::new(SyncCache::load(&file.path).expect("load"));
    let mut transport = SharedProvider::default();
    let job = coordinator
        .request(&accounts(), &prefs, NOW + 5)
        .unwrap()
        .unwrap();
    let _ = coordinator.finish(job.run(&mut transport), NOW + 5);
    assert_eq!(coordinator.view(NOW + 5).events.len(), 2);
    coordinator.save(&file.path).expect("save");
    // A file written before the deselection still holds account two's event.
    let stale = file.path.with_file_name("stale-cache.json");
    SyncCache::load(&file.path)
        .expect("load")
        .save(&stale)
        .expect("save stale copy");

    let mut scoped = Preferences::default();
    scoped.select_calendars(["one::primary".to_string()]);
    let mut transport = SharedProvider::default();
    let job = coordinator
        .request(&accounts(), &scoped, NOW + 6)
        .unwrap()
        .unwrap();
    assert_eq!(
        coordinator.view(NOW + 6).events.len(),
        1,
        "the cached sibling stops showing the moment it is deselected"
    );
    assert_eq!(
        coordinator
            .finish(job.run(&mut transport), NOW + 6)
            .disposition,
        Disposition::Applied
    );
    assert_eq!(
        transport.event_requests("one").len(),
        1,
        "the retained sibling still fetches"
    );
    assert!(
        transport.event_requests("two").is_empty(),
        "a deselected calendar fetches no event detail"
    );
    let view = coordinator.view(NOW + 6);
    assert_eq!(
        view.events
            .iter()
            .map(|event| event.calendar.as_str())
            .collect::<Vec<_>>(),
        ["one::primary"],
        "a deselected calendar leaks no event"
    );
    assert!(
        view.accounts["two"].coverage_complete,
        "a deselection is a choice, not a coverage gap"
    );
    let mut scheduler = crate::Scheduler::default();
    scheduler.reconcile_events(&view.events, NOW + 6, &scoped);
    assert_eq!(
        due_accounts(&scheduler, NOW + 6),
        BTreeSet::from(["one".to_string()]),
        "the retained sibling still schedules"
    );

    coordinator.save(&file.path).expect("save");
    let reloaded = SyncCache::load(&file.path).expect("load");
    assert!(
        reloaded.get("two").unwrap().events.is_empty(),
        "a deselected calendar leaves no stale event in the cache file"
    );
    assert!(reloaded.get("two").unwrap().covered.is_empty());
    let mut restarted = Coordinator::new(reloaded);
    let _held = restarted
        .request(&accounts(), &scoped, NOW + 7)
        .unwrap()
        .unwrap();
    let cached = restarted.view(NOW + 7);
    assert_eq!(
        cached.events.len(),
        1,
        "a restart after deselection shows no stale sibling"
    );
    assert_eq!(cached.events[0].account, "one");

    // A cache file written before the deselection cannot leak its event either:
    // the selection, not the file, decides what is shown.
    let mut offline = Coordinator::new(SyncCache::load(&stale).expect("load"));
    let _held = offline
        .request(&accounts(), &scoped, NOW + 7)
        .unwrap()
        .unwrap();
    let cached = offline.view(NOW + 7);
    assert_eq!(
        cached.events.len(),
        1,
        "a stale cache file cannot leak the deselected sibling"
    );
    assert_eq!(cached.events[0].account, "one");
    assert!(cached.accounts["two"].coverage_complete);
    assert!(!cached.degraded());

    // Reseed both, then remove account two from the inventory.
    let mut coordinator = Coordinator::new(SyncCache::load(&file.path).expect("load"));
    let mut transport = SharedProvider::default();
    let job = coordinator
        .request(&accounts(), &prefs, NOW + 8)
        .unwrap()
        .unwrap();
    let _ = coordinator.finish(job.run(&mut transport), NOW + 8);
    assert_eq!(coordinator.view(NOW + 8).events.len(), 2);

    let one_only = &accounts()[..1];
    let mut transport = SharedProvider::default();
    let job = coordinator
        .request(one_only, &prefs, NOW + 9)
        .unwrap()
        .unwrap();
    assert_eq!(
        coordinator.view(NOW + 9).events.len(),
        1,
        "a removed account stops showing before the refresh lands"
    );
    let _ = coordinator.finish(job.run(&mut transport), NOW + 9);
    assert!(
        transport.event_requests("two").is_empty(),
        "a removed account is not fetched"
    );
    let view = coordinator.view(NOW + 9);
    assert_eq!(view.events.len(), 1, "a removed account leaks no event");
    assert_eq!(view.events[0].account, "one");
    assert!(!view.accounts.contains_key("two"));
    let mut scheduler = crate::Scheduler::default();
    scheduler.reconcile_events(&view.events, NOW + 9, &prefs);
    assert_eq!(
        due_accounts(&scheduler, NOW + 9),
        BTreeSet::from(["one".to_string()]),
        "the retained sibling still schedules after the other account is removed"
    );

    coordinator.save(&file.path).expect("save");
    assert!(
        SyncCache::load(&file.path)
            .expect("load")
            .get("two")
            .is_none(),
        "a removed account leaves no record in the cache file"
    );
}

/// A failure is compared and copied into a view, so every class must be its own value.
///
/// The exact HTTP status and the rate-limit flag travel with the failure: a 429 and a
/// 503 are different answers, and neither is the coarse "unavailable" class.
#[test]
fn every_failure_class_is_its_own_value() {
    let classes = [
        Failure::Offline,
        Failure::Unavailable,
        Failure::RateLimited,
        Failure::InvalidResponse,
        Failure::Pagination,
        Failure::Conflict,
        Failure::InvalidWindow,
        Failure::Configuration,
        Failure::Reconnect,
        Failure::Storage,
        Failure::Timeout,
        Failure::Network,
        Failure::Http {
            status: 429,
            rate_limited: true,
        },
        Failure::Http {
            status: 403,
            rate_limited: true,
        },
        Failure::Http {
            status: 503,
            rate_limited: false,
        },
    ];
    for (index, failure) in classes.iter().enumerate() {
        assert!(
            !classes[..index].contains(failure),
            "a failure class repeats: {failure:?}"
        );
    }
    let failure = Failure::Http {
        status: 429,
        rate_limited: true,
    };
    let copied = failure;
    assert_eq!(copied, failure, "a view holds a copy of the failure");
}

/// One account answers with a scripted failure; every other account succeeds.
struct Scripted {
    failed: &'static str,
    failure: Failure,
}

impl Transport for Scripted {
    fn get(&mut self, request: &Request) -> Result<String, Failure> {
        if request.account == self.failed {
            return Err(self.failure);
        }
        if request.url.path().ends_with("/calendarList") {
            return Ok(
                r#"{"items":[{"id":"primary","summary":"Primary","selected":true}]}"#.into(),
            );
        }
        Ok(r#"{"items":[]}"#.into())
    }
}

/// The app names how many attempts an account has failed in a row, and the number
/// belongs to that account alone: another account's success cannot clear it.
#[test]
fn a_failed_account_exposes_its_consecutive_attempt_count_until_a_success() {
    let prefs = Preferences::default();
    let accounts = accounts();
    let mut coordinator = Coordinator::default();

    // A success records no failure and no attempts.
    let job = coordinator
        .request(&accounts[..1], &prefs, NOW)
        .unwrap()
        .unwrap();
    assert_eq!(
        coordinator
            .finish(job.run(&mut Synthetic::default()), NOW)
            .disposition,
        Disposition::Applied
    );
    let status = &coordinator.view(NOW).accounts["one"];
    assert_eq!(status.failure, None);
    assert_eq!(status.failure_count, 0);
    assert_eq!(status.fetched_at, Some(NOW));

    // Each failed attempt raises the count, keeps the exact failure, and leaves the
    // last successful fetch where it was.
    let attempts = [
        Failure::Http {
            status: 503,
            rate_limited: false,
        },
        Failure::Http {
            status: 429,
            rate_limited: true,
        },
        Failure::Timeout,
        Failure::Network,
        Failure::Offline,
    ];
    for (attempt, failure) in attempts.into_iter().enumerate() {
        let now = NOW + 1 + attempt as i64;
        let job = coordinator
            .request(&accounts, &prefs, now)
            .unwrap()
            .unwrap();
        assert_eq!(
            coordinator
                .finish(
                    job.run(&mut Scripted {
                        failed: "one",
                        failure
                    }),
                    now
                )
                .disposition,
            Disposition::Applied
        );
        let view = coordinator.view(now);
        assert_eq!(view.accounts["one"].failure, Some(failure), "{failure:?}");
        assert_eq!(view.accounts["one"].failure_count, attempt as u32 + 1);
        assert_eq!(
            view.accounts["one"].fetched_at,
            Some(NOW),
            "a failed attempt does not advance the last successful sync"
        );
        assert_eq!(
            view.accounts["two"].failure_count, 0,
            "another account's success leaves the failed account's attempt count alone"
        );
        assert_eq!(view.accounts["two"].failure, None);
        assert_eq!(view.accounts["two"].fetched_at, Some(now));
        assert!(view.degraded());
    }
    assert_eq!(
        coordinator.view(NOW + 5).accounts["one"].health,
        Health::Stale,
        "the failure count feeds the health verdict it already had"
    );

    // One success clears both the failure and the count.
    let now = NOW + 6;
    let job = coordinator
        .request(&accounts, &prefs, now)
        .unwrap()
        .unwrap();
    assert_eq!(
        coordinator
            .finish(job.run(&mut Synthetic::default()), now)
            .disposition,
        Disposition::Applied
    );
    let status = &coordinator.view(now).accounts["one"];
    assert_eq!(status.failure, None);
    assert_eq!(status.failure_count, 0);
    assert_eq!(status.fetched_at, Some(now));
    assert_eq!(status.health, Health::Fresh);
}

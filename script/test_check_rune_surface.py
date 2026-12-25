"""Synthetic Rune trees: peers must not share a hit area."""

import unittest

from check_rune_surface import check_client_groups, verify


def element(path, x, role="button", label="Extra"):
    return dict(path=path, key=path.split("/")[-1], role=role, label=label, text=label,
                rect=[x, 0, 40, 20], focusable=role != "text", inert=False,
                opacity=1, layerOpacity=1, scale=1, fill="#00000000")


class SurfaceTests(unittest.TestCase):
    def setUp(self):
        self.nodes = [
            element("agenda-heading", 0, "text", "Heute"),
            element("next-title", 40, "text", "Designrunde"),
            element("next-join", 80, label="Beitreten"),
            element("month-today", 120, label="Heute"),
            element("open-settings", 160, label="Einstellungen"),
            element("month-toggle", 200, label="Monatskalender"),
            element("month-previous", 240, label="Voriger Monat"),
            element("month-next", 280, label="Nächster Monat"),
            element("agenda-refresh", 40, label="Aktualisieren"),
            element("next-detail", 40, "text", "12:02–12:17 · in 2 Min."),
            element("presentation-mode", 80, "checkbox", "Präsentationsmodus"),
            element("new-event", 120, label="Neuer Termin"),
            element("health-toggle", 200, label="Schutzdetails"),
            element("next-info", 0, label="Details zu Designrunde"),
        ]
        for i in [4, 8, 10, 11, 12]:
            self.nodes[i]["rect"][1] = 440
        self.nodes[9]["rect"][1] = 25

    def check(self):
        verify("agenda", dict(viewport=[340, 480], scale=1, elements=self.nodes), [340, 480])

    def test_agenda_rejects_an_undersized_window(self):
        with self.assertRaisesRegex(ValueError, "340"):
            verify("agenda", dict(viewport=[340, 470], scale=1, elements=self.nodes), [340, 470])

    def test_coincident_buttons(self):
        self.nodes[4]["rect"] = self.nodes[3]["rect"]
        with self.assertRaisesRegex(ValueError, "overlap"):
            self.check()

    def test_partial_overlap_across_groups(self):
        self.nodes.append(element("toolbar/more", 41, "checkbox"))
        with self.assertRaisesRegex(ValueError, "overlap"):
            self.check()

    def test_touching_edges_and_nested_controls(self):
        self.nodes.append(element("next-join/icon", 80))
        self.check()

    def test_join_below_title_is_not_inline(self):
        self.nodes[2]["rect"] = [80, 20, 40, 20]
        with self.assertRaisesRegex(ValueError, "next-join.*inline"):
            self.check()

    def test_join_covering_title(self):
        self.nodes[2]["rect"][0] -= 10
        with self.assertRaisesRegex(ValueError, "next-join.*inline"):
            self.check()

    def test_no_passive_metadata(self):
        for value in ["privat@example.com · Team", "Google Meet", "Projekte", "Zoom"]:
            self.nodes.append(element("next-source", 0, "text", value))
            with self.assertRaisesRegex(ValueError, "metadata"):
                self.check()
            self.nodes.pop()

    def test_no_duplicate_countdown(self):
        self.nodes.append(element("agenda-countdown", 0, "text", "In 2 Min."))
        with self.assertRaisesRegex(ValueError, "timing"):
            self.check()

    def test_timing_must_include_a_german_countdown(self):
        self.nodes[9]["text"] = "12:02–12:17 · in 2 minutes"
        with self.assertRaisesRegex(ValueError, "timing"):
            self.check()

    def test_footer_is_icon_only(self):
        self.nodes.append(element("open-settings/label", 0, "text", "Einstellungen"))
        with self.assertRaisesRegex(ValueError, "icon"):
            self.check()

    def test_stale_data_needs_a_month_warning(self):
        with self.assertRaisesRegex(ValueError, "warning"):
            verify("agenda-stale", dict(viewport=[340, 480], scale=1, elements=self.nodes), [340, 480])

    def test_warning_is_unique_and_beside_the_month_only_when_stale(self):
        warning = element("agenda/month-navigation/status-warning", 244, label="Status und Hinweise")
        warning["text"] = None
        warning["rect"] = [244, 50, 24, 24]
        self.nodes[5]["rect"][1] = 52
        self.nodes.append(warning)
        tree = dict(viewport=[340, 480], scale=1, elements=self.nodes)
        verify("agenda-stale", tree, [340, 480])
        with self.assertRaisesRegex(ValueError, "warning"):
            self.check()
        warning["rect"][1] = 100
        with self.assertRaisesRegex(ValueError, "beside"):
            verify("agenda-stale", tree, [340, 480])

    def test_no_verbose_staleness_message(self):
        self.nodes.append(element("agenda-partial", 20, "text", "Termine möglicherweise unvollständig"))
        with self.assertRaisesRegex(ValueError, "warning"):
            self.check()

    def test_today_heading_is_localized(self):
        self.nodes[0]["text"] = "Today, June 16"
        with self.assertRaisesRegex(ValueError, "agenda-heading"):
            self.check()


class AccountTests(unittest.TestCase):
    def setUp(self):
        self.nodes = [
            element("pane-title", 0, "text", "Google-Konten"),
            element("pane-calendars", 40, "tab", "Kalender"),
            element("pane-alerts", 80, "tab", "Erinnerungen"),
            element("pane-browser", 120, "tab", "Browser"),
            element("pane-general", 160, "tab", "Allgemein"),
            element("client-7/client-7-add", 200, label="Konto hinzufügen"),
            element("account-acct-work-name", 320, "text", "Studio"),
            element("account-acct-work-email", 360, "text", "studio@example.com"),
            element("account-acct-personal-name", 400, "text", "Persönlich"),
            element("account-acct-personal-email", 440, "text", "privat@example.com"),
            element("client-7/client-7-name", 480, "text", "Google-Client 1"),
            element("client-7/client-7-renew", 520, label="JSON erneuern"),
            element("import-desktop-json", 240, label="JSON hinzufügen"),
            element("developer-toggle", 560, label="Client-ID eingeben"),
            element("client-7/client-7-add/label", 200, "text", "+ Konto"),
            element("settings-done", 280, label="Agenda"),
        ]
        group = element("client-7", 0, "group")
        group.update(focusable=False, rect=[0, 0, 800, 560])
        self.nodes.append(group)
        for i, label in enumerate(["Team · studio@example.com", "Projekte · studio@example.com",
                                   "Team · privat@example.com", "Familie · privat@example.com"]):
            node = element(f"switch-{i}", 720, "switch", label)
            node["rect"][1] = 100 + i * 44
            knob = element(f"switch-{i}/switch/knob", 0, "group")
            knob.update(focusable=False, rect=[742 if i != 3 else 722, 102 + i * 44, 16, 16])
            self.nodes.extend([node, knob])

    def check(self):
        verify("settings", dict(viewport=[800, 560], scale=1, elements=self.nodes), [800, 560])

    def test_equal_names_need_distinct_accounts(self):
        self.check()
        self.nodes[-4]["label"] = self.nodes[-8]["label"]
        with self.assertRaisesRegex(ValueError, "Team"):
            self.check()

    def test_account_action_must_belong_to_client(self):
        self.nodes[5]["path"] = "client-8/client-7-add"
        with self.assertRaisesRegex(ValueError, "client-7-add"):
            self.check()

    def test_manual_field_starts_closed(self):
        self.nodes.append(element("google-client-field", 600, "textbox", "OAuth-Desktop-Client-ID hinzufügen"))
        with self.assertRaisesRegex(ValueError, "google-client-field"):
            self.check()

    def test_disclosure_requires_empty_add_only_input_and_submit(self):
        field = element("google-client-field", 300, "textbox", "OAuth-Desktop-Client-ID hinzufügen")
        field["text"] = ""
        submit = element("save-client-id", 500, label="Client hinzufügen")
        tree = dict(viewport=[800, 560], scale=1, elements=[field, submit])
        verify("settings-manual", tree, [800, 560])
        field["text"] = "existing-client"
        with self.assertRaisesRegex(ValueError, "google-client-field"):
            verify("settings-manual", tree, [800, 560])
        field["text"] = ""
        submit["disabled"] = True
        with self.assertRaisesRegex(ValueError, "save-client-id"):
            verify("settings-manual", tree, [800, 560])

    def test_short_label_does_not_replace_accessible_name(self):
        self.nodes[5]["label"] = "+ Konto"
        with self.assertRaisesRegex(ValueError, "client-7-add"):
            self.check()

    def test_short_label_is_painted(self):
        self.nodes[14]["text"] = "Google-Konto hinzufügen"
        with self.assertRaisesRegex(ValueError, "client-7-add"):
            self.check()

    def test_disabled_renew_is_rejected(self):
        self.nodes[11]["disabled"] = True
        with self.assertRaisesRegex(ValueError, "client-7-renew"):
            self.check()

    def test_settings_rejects_an_oversized_window(self):
        with self.assertRaisesRegex(ValueError, "800"):
            verify("settings", dict(viewport=[900, 560], scale=1, elements=self.nodes), [900, 560])

    def test_switches_share_a_column(self):
        self.nodes[-2]["rect"][0] -= 20
        self.nodes[-1]["rect"][0] -= 20
        with self.assertRaisesRegex(ValueError, "aligned"):
            self.check()

    def test_family_starts_off(self):
        self.nodes[-1]["rect"][0] = 742
        with self.assertRaisesRegex(ValueError, "Familie"):
            self.check()


class ClientScrollTests(unittest.TestCase):
    def snapshot(self, offset):
        nodes = []

        def add(path, y, role="group", label="", height=18):
            node = element(path, 300, role, label)
            node.update(rect=[300, y - offset, 200, height], focusable=role in ("switch", "button"))
            nodes.append(node)

        add("settings-scroll", 100 + offset, height=425)
        add("settings-scroll/developer-toggle", 742, "button", "Client-ID eingeben")
        for i, accounts in enumerate([
            [("work", "Studio", "studio"), ("team", "Atelier", "atelier")],
            [("personal", "Persönlich", "privat"), ("club", "Verein", "verein")],
        ]):
            y = 110 + 320 * i
            client = f"client-{i + 7}"
            group = f"settings-scroll/{client}"
            add(group, y, height=310)
            add(f"{group}/{client}-name", y, "text", f"Google-Client {i + 1}")
            add(f"{group}/{client}-add", y + 25, "button", "Konto hinzufügen")
            add(f"{group}/{client}-add/label", y + 25, "text", "+ Konto")
            add(f"{group}/{client}-renew", y + 50, "button", "JSON erneuern")
            for key, name, email in accounts:
                y += 85
                row = f"{group}/account-group-acct-{key}"
                add(row, y, height=80)
                add(f"{row}/account-acct-{key}-name", y, "text", name)
                add(f"{row}/account-acct-{key}-email", y + 25, "text", f"{email}@example.com")
                calendar = f"{key}-primary" if key in ("work", "personal") else "primary"
                add(f"{row}/calendar-acct-{key}::{calendar}-enabled", y + 50, "switch",
                    f"Team · {email}@example.com")
        return dict(viewport=[800, 560], scale=1, elements=nodes)

    def test_scrolling_must_reveal_both_clients(self):
        check_client_groups([self.snapshot(0), self.snapshot(250)])
        with self.assertRaisesRegex(ValueError, "never visible"):
            check_client_groups([self.snapshot(0), self.snapshot(0)])

    def test_wrong_owner_is_rejected(self):
        tree = self.snapshot(250)
        row = next(n for n in tree["elements"] if n["key"] == "account-group-acct-club")
        row["path"] = row["path"].replace("client-8", "client-7")
        with self.assertRaisesRegex(ValueError, "wrong accounts"):
            check_client_groups([self.snapshot(0), tree])

    def test_disclosure_below_the_fold_must_be_reachable(self):
        with self.assertRaisesRegex(ValueError, "developer-toggle"):
            check_client_groups([self.snapshot(0), self.snapshot(200)])

    def test_shared_calendar_must_be_account_scoped(self):
        tree = self.snapshot(250)
        switch = next(n for n in tree["elements"] if n["key"] == "calendar-acct-club::primary-enabled")
        switch["key"] = "calendar-acct-team::primary-enabled"
        with self.assertRaisesRegex(ValueError, "verein@example.com"):
            check_client_groups([self.snapshot(0), tree])


class CompactTests(unittest.TestCase):
    def setUp(self):
        self.nodes = [
            element("alert-countdown", 0, "text", "<1 Min."),
            element("alert-title", 40, "heading", "Designrunde"),
            element("alert-overlap-0", 80, "tab", "First meeting"),
            element("alert-overlap-1", 120, "tab", "Second meeting"),
            element("alert-join", 160, label="Meeting beitreten"),
            element("alert-snooze", 200, label="Später erinnern"),
            element("compact-timer", 240, "text", "Vollbild in 00:30"),
            element("compact-expand", 280, label="Vollbild"),
        ]

    def check(self, nodes):
        verify("compact", dict(viewport=[470, 304], scale=1, elements=nodes), [470, 304])

    def test_each_required_element(self):
        self.check(self.nodes)
        for i, node in enumerate(self.nodes):
            with self.subTest(key=node["key"]), self.assertRaisesRegex(ValueError, node["key"]):
                self.check(self.nodes[:i] + self.nodes[i + 1:])

    def test_clipped_expand(self):
        self.nodes[-1]["rect"][1] = 285
        with self.assertRaisesRegex(ValueError, "compact-expand: clipped"):
            self.check(self.nodes)

    def test_overlapping_tabs(self):
        self.nodes[3]["rect"] = self.nodes[2]["rect"]
        with self.assertRaisesRegex(ValueError, "overlapping controls"):
            self.check(self.nodes)

    def test_staggered_primary_actions(self):
        self.nodes[5]["rect"][1] = 8
        with self.assertRaisesRegex(ValueError, "alert-snooze.*aligned"):
            self.check(self.nodes)

    def test_compact_timer_is_localized(self):
        self.nodes[6]["text"] = "Expands in 00:30"
        with self.assertRaisesRegex(ValueError, "compact-timer"):
            self.check(self.nodes)


class StressTests(unittest.TestCase):
    def setUp(self):
        self.nodes = [
            element("alert-title", 0, "heading",
                    "Quarterly cross-functional roadmap review with the platform team, sync"),
            element("alert-countdown", 40, "text", "1 Min."),
            element("alert-overlap-prev", 80, label="Vorheriger Termin: Projektstart"),
            element("alert-overlap-next", 160, label="Nächster Termin: Projektstart"),
            element("alert-join", 160, label="Beitreten"),
            element("alert-snooze", 200, label="Snooze"),
            element("alert-snooze-options", 240, label="Weitere Zeiten"),
            element("alert-snooze-30", 280, label="30s"),
            element("alert-snooze-60", 320, label="1m"),
            element("alert-snooze-98", 360, label="Bis 10 Sek. vorher"),
            element("alert-dismiss-hold", 400, label="Erinnerung stoppen"),
            element("alert-mute", 440, label="Hier bleiben"),
            element("alert-snooze-all", 480, label="Alle später erinnern"),
            element("room", 520, "text", "Room 4 · Third floor"),
            element("warning", 560, "text", "Kalenderdaten eventuell veraltet"),
            element("alert-overlap-count", 120, "text", "2 von 2"),
            element("alert-snooze/delay", 510, "text", "1 Min."),
        ]
        self.nodes[4]["rect"] = [264, 400, 180, 48]
        self.nodes[5]["rect"] = [456, 400, 180, 48]
        self.nodes[10]["rect"] = [264, 460, 372, 48]

    def check(self):
        verify("alert-stress", dict(viewport=[900, 720], scale=1, elements=self.nodes), [900, 720])

    def test_snooze_choice_overlaps_dismiss(self):
        self.check()
        self.nodes[9]["rect"] = self.nodes[10]["rect"]
        with self.assertRaisesRegex(ValueError, "overlapping controls"):
            self.check()

    def test_arrow_cannot_cover_the_count(self):
        self.nodes[2]["rect"][0] += 10
        with self.assertRaisesRegex(ValueError, "overlap-count"):
            self.check()

    def test_wrong_navigation_destination(self):
        self.nodes[3]["label"] = "Nächster Termin: Designrunde"
        with self.assertRaisesRegex(ValueError, "alert-overlap-next"):
            self.check()

    def test_boxed_navigation_is_rejected(self):
        self.nodes[2]["fill"] = "#202020ff"
        with self.assertRaisesRegex(ValueError, "unboxed"):
            self.check()

    def test_unreachable_snooze_all(self):
        self.nodes[12]["rect"][1] = 701
        with self.assertRaisesRegex(ValueError, "alert-snooze-all: clipped"):
            self.check()

    def test_missing_relative_snooze(self):
        del self.nodes[9]
        with self.assertRaisesRegex(ValueError, "Bis 10 Sek. vorher"):
            self.check()

    def test_stop_spans_both_actions(self):
        self.nodes[10]["rect"][2] -= 40
        with self.assertRaisesRegex(ValueError, "alert-dismiss-hold"):
            self.check()

    def test_primary_snooze_cannot_show_two_minutes(self):
        self.nodes[-1]["text"] = "2 Min."
        with self.assertRaisesRegex(ValueError, "alert-snooze"):
            self.check()

    def test_primary_snooze_respects_imminent_start(self):
        self.nodes[1]["text"] = "1 Min."
        self.nodes[-1]["text"] = "55 Sek."
        self.check()

    def test_seconds_are_not_a_meeting_countdown(self):
        self.nodes[1]["text"] = "01:48"
        with self.assertRaisesRegex(ValueError, "alert-countdown"):
            self.check()

    def test_subminute_countdown_cannot_offer_a_full_minute(self):
        self.nodes[1]["text"] = "<1 Min."
        with self.assertRaisesRegex(ValueError, "alert-snooze"):
            self.check()


if __name__ == "__main__":
    unittest.main()

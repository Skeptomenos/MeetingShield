"""Verify the painted content and accessible controls of a Rune demo snapshot."""

import json
import re
import sys


CALENDARS = {
    "Team · studio@example.com": True,
    "Projekte · studio@example.com": True,
    "Team · privat@example.com": True,
    "Familie · privat@example.com": False,
}

SURFACES = {
    "agenda": [
        ("agenda-heading", "text", "Heute"),
        ("next-detail", "text", None),
        ("next-title", "text", "Designrunde"),
        ("next-info", "button", "Details zu Designrunde"),
        ("next-join", "button", "Beitreten"),
        ("month-toggle", "button", "Monatskalender"),
        ("month-previous", "button", "Voriger Monat"),
        ("month-today", "button", "Heute"),
        ("month-next", "button", "Nächster Monat"),
        ("open-settings", "button", "Einstellungen"),
        ("presentation-mode", "checkbox", "Präsentationsmodus"),
        ("new-event", "button", "Neuer Termin"),
        ("agenda-refresh", "button", "Aktualisieren"),
    ],
    "alert": [
        ("alert-overlap-prev", "button", "Vorheriger Termin: Projektstart"),
        ("alert-overlap-count", "text", "1 von 2"),
        ("alert-overlap-next", "button", "Nächster Termin: Projektstart"),
        ("alert-title", "heading", "Designrunde"),
        ("alert-countdown", "text", None),
        ("alert-join", "button", "Beitreten"),
        ("alert-snooze", "button", "Snooze"),
        ("alert-mute", "button", "Hier bleiben"),
        ("alert-dismiss-hold", "button", "Erinnerung stoppen"),
    ],
    "alert-timeline": [
        ("alert-title", "heading", "Designrunde"),
        ("alert-countdown", "text", "2 Min."),
        ("alert-join", "button", "Beitreten"),
        ("alert-snooze", "button", "Snooze"),
        ("alert-dismiss-hold", "button", "Erinnerung stoppen"),
        ("alert-day-panel", "group", None),
        (None, "text", "Tagesübersicht"),
        ("day-event-1", "group", None),
        ("day-now", "group", None),
        (None, "text", "Jetzt · 12:00"),
        ("day-group-0", "text", "2 Termine mit Überschneidung"),
        ("day-parallel-0", "button", "Termin anzeigen: Designrunde"),
        ("day-selected", "text", "Ausgewählt"),
        ("day-parallel-1", "button", "Termin anzeigen: Projektstart"),
        ("day-group-1", "text", "3 Termine mit Überschneidung"),
        ("day-event-4", "group", None),
        ("day-event-5", "group", None),
    ],
    "alert-stress": [
        ("alert-title", "heading", "Quarterly cross-functional roadmap review with the platform team, sync"),
        ("alert-countdown", "text", None),
        (None, "text", "Room 4 · Third floor"),
        (None, "text", "Kalenderdaten eventuell veraltet"),
        ("alert-overlap-prev", "button", "Vorheriger Termin: Projektstart"),
        ("alert-overlap-count", "text", "2 von 2"),
        ("alert-overlap-next", "button", "Nächster Termin: Projektstart"),
        ("alert-join", "button", "Beitreten"),
        ("alert-snooze", "button", "Snooze"),
        ("alert-snooze-options", "button", "Weitere Zeiten"),
        ("alert-snooze-30", "button", "30s"),
        ("alert-snooze-60", "button", "1m"),
        # This key includes the number of seconds remaining when the scene starts.
        (None, "button", "Bis 10 Sek. vorher"),
        ("alert-dismiss-hold", "button", "Erinnerung stoppen"),
        ("alert-mute", "button", "Hier bleiben"),
        ("alert-snooze-all", "button", "Alle später erinnern"),
    ],
    "compact": [
        ("alert-countdown", "text", None),
        ("alert-title", "heading", "Designrunde"),
        ("alert-overlap-0", "tab", None),
        ("alert-overlap-1", "tab", None),
        ("alert-join", "button", "Meeting beitreten"),
        ("alert-snooze", "button", "Später erinnern"),
        ("compact-timer", "text", None),
        ("compact-expand", "button", "Vollbild"),
    ],
    "fallback": [
        ("fallback-1", "group", None),
        ("fallback-headline-1", "text", "Meeting konnte nicht geöffnet werden"),
        ("fallback-detail-1", "text", "Zoom ist nicht installiert oder wurde nicht gefunden."),
        ("fallback-timer-1", "text", None),
        ("fallback-open-again-1", "button", "Erneut öffnen"),
        ("fallback-dismiss-1", "button", "Verwerfen"),
        ("fallback-close-1", "button", "Hinweis schließen"),
    ],
    "settings": [
        ("pane-title", "text", "Kalender"),
        ("pane-calendars", "tab", "Kalender"),
        ("pane-alerts", "tab", "Erinnerungen"),
        (None, "tab", "Browser"),
        ("pane-general", "tab", "Allgemein"),
        ("settings-done", "button", "Agenda"),
        ("account-acct-work-name", "text", "Studio"),
        ("account-acct-work-email", "text", "studio@example.com"),
        ("account-acct-personal-name", "text", "Persönlich"),
        ("account-acct-personal-email", "text", "privat@example.com"),
        ("add-toggle", "button", "Hinzufügen"),
        *((None, "switch", label) for label in CALENDARS),
    ],
    "settings-manual": [
        ("import-desktop-json", "button", "JSON-Datei wählen…"),
        ("google-client-field", "textbox", "OAuth-Desktop-Client-ID hinzufügen"),
        ("save-client-id", "button", "Client hinzufügen"),
    ],
}


def client_groups(nodes, count=None):
    groups = [n for n in nodes if (n.get("key") or "").startswith("client-")
              and n["key"][7:].isdigit() and n["role"] == "group"]
    if not groups or len(groups) != (count or len(groups)) or len({n["key"] for n in groups}) != len(groups):
        raise ValueError(f"expected {count or 'some'} distinct Google client groups")
    return groups


def check_add_label(button, paths):
    label = paths.get(button["path"] + "/label")
    if not label or label.get("text") != "Verbinden" or label["opacity"] <= 0 or label["layerOpacity"] <= 0:
        raise ValueError(f"{button['key']}: expected visible Verbinden")
    x, y, w, h = button["rect"]
    a, b, width, height = label["rect"]
    if not (width > 0 and height > 0 and x <= a and y <= b
            and a + width <= x + w + .02 and b + height <= y + h + .02):
        raise ValueError(f"{button['key']}: clipped Verbinden")


def check_peers(elements, paths, width, height):
    controls = []
    for node in elements:
        if not node["focusable"]:
            continue
        path = node["path"]
        left, top, right, bottom = 0, 0, width, height
        ancestor = node
        while ancestor:
            if (ancestor["inert"] or ancestor["opacity"] <= 0
                    or ancestor["layerOpacity"] <= 0 or ancestor["scale"] <= 0):
                break
            if ancestor is node or ancestor.get("clips"):
                x, y, w, h = ancestor["rect"]
                left, top = max(left, x), max(top, y)
                right, bottom = min(right, x + w), min(bottom, y + h)
            ancestor = paths.get(ancestor["path"].rpartition("/")[0])
        else:
            for other, x1, y1, x2, y2 in controls:
                if path.startswith(other + "/") or other.startswith(path + "/"):
                    continue
                # Rune serializes coordinates to hundredths of a point.
                if (min(right, x2) - max(left, x1) > 0.02
                        and min(bottom, y2) - max(top, y1) > 0.02):
                    raise ValueError(f"overlapping controls: {other} and {path}")
            controls.append((path, left, top, right, bottom))


def check_snooze(elements, button, countdown):
    # Only the first two minute buckets can shorten the demo's one-minute snooze.
    # The exact ten-second cutoff is tested against the scheduler in alerts.rs.
    if countdown == "<1 Min.":
        expected = {f"{delay} Sek." for delay in range(1, 50)}
    elif countdown == "1 Min.":
        expected = {"1 Min."} | {f"{delay} Sek." for delay in range(50, 60)}
    else:
        expected = {"1 Min."}
    if not any(node["path"].startswith(button["path"] + "/") and node.get("text") in expected
               for node in elements):
        raise ValueError(f"alert-snooze: expected {sorted(expected)} for countdown {countdown}")


def verify(surface, tree, size):
    width, height = size
    expanded = surface == "agenda-stale-expanded"
    agenda = surface in ("agenda", "agenda-stale") or expanded
    design_size = [340, 480] if agenda else {"settings": [800, 560], "settings-manual": [800, 560]}.get(surface)
    if design_size and size != design_size:
        raise ValueError(f"{surface}: expected {design_size} pt, got {size}")
    if tree["viewport"] != size or tree["scale"] != 1:
        raise ValueError(f"unexpected viewport {tree['viewport']} at scale {tree['scale']}")
    elements = tree["elements"]
    paths = {node["path"]: node for node in elements}
    bounds = {}
    required = {}
    checks = SURFACES["agenda" if agenda else surface]
    if agenda:
        warnings = [n for n in elements if n.get("key") == "status-warning"]
        if len(warnings) != int(surface != "agenda"):
            raise ValueError(f"{surface}: unexpected month warning count: {len(warnings)}")
        # Without a problem the shield is a sign, not a control that opens an empty panel.
        checks = checks + [("health-toggle", "button", "Schutzdetails") if warnings
                           else ("health-toggle", "img", "Schutz aktiv")]
        if not warnings and any(n.get("key") == "status-details" for n in elements):
            raise ValueError("status panel without a problem")
        if warnings:
            checks = checks + [("status-warning", "button", "Status und Hinweise")]
        if expanded:
            checks = checks + [("health-refresh", "button", "Aktualisieren"),
                               ("health-open-settings", "button", "Einstellungen")]
    if surface == "settings":
        if any(n.get("key") in ("google-client-field", "save-client-id") for n in elements):
            raise ValueError("google-client-field and submit must start closed")
        group, = client_groups(elements, 1)
    if surface == "settings-manual":
        checks = checks + [(f"{group['key']}-add", "button", "Konto verbinden")
                           for group in client_groups(elements)]
    for key, role, expected in checks:
        action = role in ("button", "tab", "switch", "textbox", "checkbox")
        field = "label" if action or role == "img" else "text"
        if key is None:
            matches = [node for node in elements if node.get(field) == expected and node["role"] == role]
            key = expected
        else:
            matches = [node for node in elements if node.get("key") == key]
        if len(matches) != 1:
            raise ValueError(f"{key}: expected one element, found {len(matches)}")
        node = matches[0]
        if key == "google-client-field" and node.get("text") != "":
            raise ValueError("google-client-field must start empty")
        if surface == "settings" and key.startswith("account-") and not node["path"].startswith(group["path"] + "/"):
            raise ValueError(f"{key}: outside the client group")
        if key.endswith("-add"):
            check_add_label(node, paths)
        required[key] = node
        value = node.get(field)
        if node["role"] != role or (role != "group" and not value) or (expected and value != expected):
            raise ValueError(f"{key}: unexpected {node['role']} {value!r}")
        if key == "alert-countdown" and value != "Jetzt":
            minutes = r"(?:[1-9]|[1-5]\d) Min\."
            if not re.fullmatch(rf"(?:<1 Min\.|[1-9]\d* Std\.(?:\s{minutes})?|{minutes})", value):
                raise ValueError(f"{key}: expected German hours and minutes, got {value!r}")
        if key == "compact-timer" and not value.startswith("Vollbild in "):
            raise ValueError(f"compact-timer: unexpected countdown {value!r}")
        if action and (not node["focusable"] or node.get("disabled")):
            raise ValueError(f"{key}: disabled or not focusable")
        if role == "img" and node["focusable"]:
            raise ValueError(f"{key}: must not take focus")
        x, y, w, h = node["rect"]
        bounds[key] = node["rect"]
        if role == "switch":
            # Rune's snapshot omits checked. Check the painted knob against the fixture.
            knob = paths.get(node["path"] + "/switch/knob")
            if not knob:
                raise ValueError(f"{key}: missing switch knob")
            left, top, wide, high = knob["rect"]
            if not (x <= left < left + wide <= x + w and y <= top < top + high <= y + h):
                raise ValueError(f"{key}: knob outside switch")
            if (left + wide / 2 > x + w / 2) != CALENDARS[value]:
                raise ValueError(f"{key}: unexpected calendar selection")
        if not (w > 0 and h > 0 and x >= 0 and y >= 0
                and x + w <= width + 0.02 and y + h <= height + 0.02):
            raise ValueError(f"{key}: clipped or empty bounds {node['rect']}")
        while node:
            left, top, wide, high = node["rect"]
            if (node.get("key") in ("settings-scroll", "agenda-scroll") or (expanded and node.get("clips"))) and not (
                    left <= x and top <= y and x + w <= left + wide + .02 and y + h <= top + high + .02):
                raise ValueError(f"{key}: clipped by {node.get('key') or node['path']}")
            if (node["inert"] or node["opacity"] <= 0 or node["layerOpacity"] <= 0
                    or node["scale"] <= 0 or wide <= 0 or high <= 0
                    or not (left <= x + w / 2 <= left + wide
                            and top <= y + h / 2 <= top + high)):
                raise ValueError(f"{key}: hidden by {node['path']} {node['rect']}")
            node = paths.get(node["path"].rpartition("/")[0])
    check_peers(elements, paths, width, height)
    if surface == "alert-timeline":
        if any(n.get("text") == "Kalenderdaten nicht bestätigt" for n in elements):
            raise ValueError("confirmed timeline shows an unknown coverage warning")
        panel_x, panel_y, panel_w, panel_h = bounds["alert-day-panel"]
        if (panel_w != 340 or abs(panel_h - 640) > 1
                or abs(panel_x + panel_w / 2 - width * .81) > 1
                or abs(panel_y + panel_h / 2 - height / 2) > 1):
            raise ValueError("expected a 340 × 640 pt timeline at 81% of screen width")
        for key in ("alert-countdown", "alert-title", "alert-dismiss-hold"):
            left, _, wide, _ = bounds[key]
            if abs(left + wide / 2 - width / 2) > 1 or left + wide > panel_x - 12:
                raise ValueError(f"{key} must stay centered and clear of the timeline")
        left = bounds["alert-join"][0]
        right, _, wide, _ = bounds["alert-snooze"]
        if abs((left + right + wide) / 2 - width / 2) > 1:
            raise ValueError("primary actions must be centered together")
        background = paths["surface"]["fill"]
        for node in elements:
            x, y, w, h = node["rect"]
            if node["fill"] in ("#00000000", background):
                continue
            if width / 2 - 2 <= x <= panel_x and h >= panel_h - 1 and w > 0:
                raise ValueError("timeline must share the background without a divider")
        if any(n.get("key") in ("alert-switcher", "alert-overlap-next") for n in elements):
            raise ValueError("redundant alert switcher")
        bottom = 0
        for key in ("day-event-1", "day-now", "day-group-0", "day-parallel-0",
                    "day-parallel-1", "day-group-1", "day-event-4", "day-event-5"):
            x, y, w, h = bounds[key]
            if x < panel_x or x + w > panel_x + panel_w + .02 or y < bottom - 0.02:
                raise ValueError(f"{key}: misplaced or overlapping timeline row")
            bottom = y + h
        for ordinal, title in [(1, "Morgenrunde"), (4, "Planung"), (5, "Werkstatt")]:
            row = required[f"day-event-{ordinal}"]
            children = [n for n in elements if n["path"].startswith(row["path"] + "/")]
            if (row["focusable"] or any(n["focusable"] for n in children)
                    or not any(n.get("text") == title for n in children)):
                raise ValueError(f"expected passive appointment: {title}")
        check_snooze(elements, required["alert-snooze"], required["alert-countdown"]["text"])
    if surface == "settings":
        edges = [bounds[key][0] + bounds[key][2] for key in CALENDARS]
        if max(edges) - min(edges) > 1:
            raise ValueError("calendar switches must be right aligned")
    if agenda:
        if warnings:
            if "/month-navigation/" not in warnings[0]["path"]:
                raise ValueError("warning outside month header")
            x, y, w, h = bounds["month-toggle"]
            left, top, _, high = warnings[0]["rect"]
            if not (x + w - .02 <= left <= x + w + 12 and abs(y + h / 2 - top - high / 2) <= 1):
                raise ValueError("warning must sit beside the month")
            if "agenda-count" in {n.get("key") for n in elements}:
                raise ValueError("stale agenda cannot claim a complete count")
        detail = required["next-detail"]["text"]
        clock = r"(?:[01]\d|2[0-3]):[0-5]\d"
        if not re.fullmatch(rf"{clock}–{clock} · in (?:<1|1|2) Min\.", detail):
            raise ValueError(f"unexpected agenda timing: {detail}")
        for node in elements:
            text = node.get("text") or ""
            if not expanded and any(word in text.lower() for word in ("veraltet", "unvollständig", "nicht aktuell",
                                                     "nicht bestätigt", "out of date", "cached meetings")):
                raise ValueError("verbose warning on collapsed agenda")
            if any(value in text for value in ("@", "Team", "Projekte", "Familie", "Google Meet", "Zoom")):
                raise ValueError(f"agenda metadata visible before interaction: {text}")
            if node.get("key") == "agenda-countdown" or (text != detail and re.search(r"\b[Ii]n .*Min\.", text)):
                raise ValueError("duplicate agenda timing")
        for key in ("open-settings", "presentation-mode", "health-toggle", "new-event", "agenda-refresh"):
            path = required[key]["path"] + "/"
            if bounds[key][1] < height - 60:
                raise ValueError(f"{key}: outside the footer")
            if any(n["path"].startswith(path) and n.get("text") for n in elements):
                raise ValueError(f"{key}: expected icon only")
        x, y, w, h = bounds["next-title"]
        left, top, _, height = bounds["next-join"]
        if left < x + w - 0.02 or not top <= y + h / 2 <= top + height:
            raise ValueError("next-join must sit inline to the right of next-title")
    if surface in ("alert", "compact", "alert-stress"):
        x, y, w, h = bounds["alert-join"]
        left, top, wide, height = bounds["alert-snooze"]
        if left < x + w - 0.02 or abs(top - y) > 1 or abs(height - h) > 1:
            raise ValueError("alert-snooze must be aligned with alert-join")
        if surface != "compact":
            prev = bounds["alert-overlap-prev"]
            count = bounds["alert-overlap-count"]
            following = bounds["alert-overlap-next"]
            if (prev[0] + prev[2] > count[0] + 0.02 or count[0] + count[2] > following[0] + 0.02
                    or any(abs(y + h / 2 - count[1] - count[3] / 2) > 1
                           for _, y, _, h in (prev, following))):
                raise ValueError("alert-overlap-count must sit between aligned navigation buttons")
            if any(node.get("role") == "tab" for node in elements):
                raise ValueError("full-screen alert still contains meeting tabs")
            for node in elements:
                if node.get("key") in ("alert-switcher", "alert-overlap-prev", "alert-overlap-next",
                                       "alert-overlap-count") and node["fill"] != "#00000000":
                    raise ValueError(f"{node['key']}: expected unboxed navigation")
            check_snooze(elements, required["alert-snooze"], required["alert-countdown"]["text"])
            stop = bounds["alert-dismiss-hold"]
            if (abs(w - wide) > 1 or abs(stop[0] - x) > 1 or stop[1] < y + h - 0.02
                    or abs(stop[0] + stop[2] - left - wide) > 1 or abs(stop[3] - h) > 1):
                raise ValueError("alert-dismiss-hold must span both equal primary actions")


def check_client_groups(trees):
    owners = [
        [("work", "Studio", "studio"), ("team", "Atelier", "atelier")],
        [("personal", "Persönlich", "privat"), ("club", "Verein", "verein")],
    ]
    visible = set()
    positions = []
    for tree in trees:
        if tree["viewport"] != [800, 560] or tree["scale"] != 1:
            raise ValueError("multi-client Settings must render at 800 × 560")
        nodes = tree["elements"]
        paths = {node["path"]: node for node in nodes}
        check_peers(nodes, paths, 800, 560)
        groups = client_groups(nodes, 2)
        positions.append(groups[0]["rect"][1])
        scroll, = [n for n in nodes if n.get("key") == "settings-scroll"]
        left, top, width, height = scroll["rect"]
        for index, group in enumerate(groups):
            children = [n for n in nodes if n["path"].startswith(group["path"] + "/")]
            accounts = [n["key"] for n in children
                        if (n.get("key") or "").startswith("account-group-")]
            if accounts != [f"account-group-acct-{key}" for key, _, _ in owners[index]]:
                raise ValueError(f"wrong accounts in {group['key']}: {accounts}")
            required = []
            for key, name, email in owners[index]:
                calendar = f"{key}-primary" if key in ("work", "personal") else "primary"
                required.extend([(f"account-acct-{key}-name", "text", name),
                                 (f"account-acct-{key}-email", "text", f"{email}@example.com"),
                                 (f"calendar-acct-{key}::{calendar}-enabled", "switch", f"Team · {email}@example.com")])
            for key, role, value in required:
                field = "text" if role == "text" else "label"
                matches = [n for n in children if n.get("key") == key and n["role"] == role and n.get(field) == value]
                if len(matches) != 1:
                    raise ValueError(f"{group['key']}: expected one {role} {value}")
                node = matches[0]
                if role != "text" and (not node["focusable"] or node.get("disabled")):
                    raise ValueError(f"unavailable control: {value}")
                x, y, w, h = node["rect"]
                if not (w > 0 and h > 0 and left <= x and top <= y
                        and x + w <= left + width + .02 and y + h <= top + height + .02):
                    continue
                while node:
                    if node["inert"] or min(node["opacity"], node["layerOpacity"], node["scale"]) <= 0:
                        break
                    node = paths.get(node["path"].rpartition("/")[0])
                else:
                    visible.add(key)
            if tree is trees[-1]:
                for key, role, value in required:
                    if key not in visible:
                        raise ValueError(f"{group['key']}: never visible after scrolling: {value}")
    # At rest every account fits. The open add panel is what makes the page scroll.
    if len(positions) != 3 or positions[2] >= positions[1]:
        raise ValueError("Settings content did not scroll")
    verify("settings-manual", trees[1], [800, 560])


if __name__ == "__main__":
    name, path, dimensions, *scrolled = sys.argv[1:]
    with open(path, encoding="utf-8") as source:
        tree = json.load(source)
    if name == "settings-multiclient":
        trees = [tree]
        for snapshot in scrolled:
            with open(snapshot, encoding="utf-8") as source:
                trees.append(json.load(source))
        check_client_groups(trees)
    else:
        verify(name, tree, [int(n) for n in dimensions.split("x")])

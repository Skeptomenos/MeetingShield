# Swift material-fingerprint oracle

`swift-fingerprints.json` is generated from the **shipped Swift implementation**, not
from a Rust re-implementation. `generate.sh` compiles:

- `Sources/Models/CalendarModels.swift` — `materialFingerprint(detectedLinks:)` and
  `ISO8601DateFormatter.stableString(from:)`,
- `Sources/Services/MeetingLinkExtractor.swift` — the link extraction the app feeds
  into the fingerprint,
- `Stubs.swift` — a stand-in for `MenuVisibilityWindow`, the one type
  `CalendarModels.swift` mentions from another file (it is unrelated to the
  fingerprint),
- `SwiftMaterialFingerprintGenerator.swift` — the synthetic cases and the JSON writer.

```bash
bash engine/tests/fixtures/material/generate.sh
```

The script compiles and runs locally with `swiftc`. It uses no network, no saved
settings, no keychain and no user data.

## What a case carries

| Field | Meaning |
| --- | --- |
| `name` | What the case pins. |
| `startReference`, `endReference` | The two instants as Swift reference seconds (`Date.timeIntervalSinceReferenceDate`), printed by the generator from the values it hashed. |
| `startString`, `endString` | `ISO8601DateFormatter.stableString(from:)` for those instants. |
| `event` | The material the fingerprint sees: calendar, title, meeting room, event type, RSVP status, and the inputs the extractor reads (conference URIs, location, description). |
| `links` | `MeetingLink.normalizedURLString` for every link the real extractor found, in extractor order. |
| `fingerprint` | `materialFingerprint(detectedLinks:)` over the extractor's own output: 64 lowercase hex characters. |

## What it pins

- The eight pieces and their `U+001F` separator, and the `|`-joined sorted link list.
- `stableString`'s `yyyy-MM-ddTHH:mm:ss.SSSZ` layout in UTC, including the
  millisecond rounding Foundation applies to the millisecond-resolution double it
  hands the formatter: `….0005` renders `.001`, `….0004999` renders `.000`,
  `….9995` carries into the next second, and a negative fraction such as `-1.0005`
  renders `…23:59:59.000Z`.
- That `nil` and `""` meeting rooms hash alike, that a link found in two places
  hashes once, and that title, room, event type, RSVP status, calendar, link and
  one-second time changes all change the digest.
- That the link set the engine derives matches the Swift extractor on every case.

The Rust side lives in `engine/src/material.rs`; its tests embed this file with
`include_str!` and reproduce every value.

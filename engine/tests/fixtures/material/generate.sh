#!/usr/bin/env bash
# Regenerate `swift-fingerprints.json` from the shipped Swift sources.
#
# Usage: bash engine/tests/fixtures/material/generate.sh
#
# Compiles the real `CalendarModels.swift` and `MeetingLinkExtractor.swift` with the
# generator, so the oracle is the app's own code. Synthetic only: no network, no
# saved settings, no user data.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../../.." && pwd)"

calendar_models="$root/Sources/Models/CalendarModels.swift"
link_extractor="$root/Sources/Services/MeetingLinkExtractor.swift"
for source in "$calendar_models" "$link_extractor"; do
    [[ -f "$source" ]] || { echo "missing source: $source" >&2; exit 1; }
done

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

echo "==> compiling the oracle"
swiftc -O \
    "$calendar_models" \
    "$link_extractor" \
    "$here/Stubs.swift" \
    "$here/SwiftMaterialFingerprintGenerator.swift" \
    -o "$tmp/generator"

echo "==> writing $here/swift-fingerprints.json"
SWIFT_VERSION="$(swift --version 2>&1 | head -1)" "$tmp/generator" > "$here/swift-fingerprints.json"
echo "==> done"

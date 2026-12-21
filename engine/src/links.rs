//! Meeting-link identification, ported from the Swift `MeetingLinkExtractor`.
//!
//! The Swift extractor scans free text with one broad regular expression and
//! lets a classifier decide what counts as a conferencing link. This module
//! reproduces the same candidate scan (hand-written, because the engine crate
//! does not depend on a regex engine), the same normalisation, the same
//! provider classification, the same de-duplication and the same ordering.
//!
//! # Public API
//!
//! | Item | Purpose |
//! | --- | --- |
//! | [`LinkKind`] | Provider bucket: Google Meet, Zoom, Teams, Webex, generic. |
//! | [`LinkSource`] | Where a link was found: conference metadata, location, description. |
//! | [`MeetingLink`] | One normalised join URL with its kind and source. |
//! | [`extract_urls`] | Extract joinable URLs from one piece of free text. |
//! | [`conference_link`] | Turn one Google `conferenceData` entry point into a link. |
//! | [`identify_links`] | Combine metadata, location and description links, de-duplicated and ordered. |
//! | [`text_contains_url`] | Whether text contains any joinable URL. |
//! | [`normalize_web_url`] | Canonical form of any absolute web URL, used for Google's `htmlLink`. |
//! | [`join_url`] | The URL a launcher should open, if any. |
//!
//! # Parity notes
//!
//! * Scheme and host are lower-cased, the path keeps its case. `meet.google.com/abc`
//!   without a scheme becomes `https://meet.google.com/abc`.
//! * Trailing `. , ) ; ]` characters are trimmed from a candidate, exactly as
//!   the Swift `trimmingCharacters(in:)` call does.
//! * A candidate must start at a word boundary, so `xhttps://example.com` yields
//!   `example.com`, not `xhttps://example.com`.
//! * On an unknown host only exact `join`, `meet`, `meeting`, `meetings` path
//!   segments, or a segment starting with `meeting-`, mark a link. Editorial
//!   URLs such as `/posts/why-meetings-suck` and `/join-our-newsletter` stay out.
//! * Ordering is by source rank (conference metadata, then location, then
//!   description), then by normalised URL string. The first link is the one
//!   [`join_url`] returns, so conference metadata always wins a tie.
//! * Case-insensitive text comparison uses Unicode lower-casing rather than
//!   Swift's locale-aware comparison; only the ordering of two different URLs
//!   in the same source group can differ, and only for non-ASCII paths.
//! * The label character class follows ICU `\w`: letters, digits, connector
//!   punctuation, combining marks and join controls. The mark blocks are listed by
//!   hand because the engine carries no Unicode category data, so a script outside
//!   that table still ends a label early. Text in the listed scripts, including a
//!   host pasted in decomposed (NFD) form, scans like Swift.
//!
//! # Inherited quirk
//!
//! Swift's Webex test is `host.contains("webex.com")`, not a domain match. The
//! port keeps that behaviour so both implementations agree; a hostile host such
//! as `webex.com.example.net` is classified as Webex. The unit test
//! `webex_host_containment_quirk_is_preserved` pins it.

use serde::{Deserialize, Serialize};
use url::Url;

/// The provider bucket for a meeting link.
///
/// The serialised names match the Swift `MeetingLinkKind` raw values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LinkKind {
    /// `meet.google.com`.
    GoogleMeet,
    /// Zoom (`zoom.us`, `zoom.com`, `zoomgov.com` and their sub-domains).
    Zoom,
    /// Microsoft Teams (`teams.microsoft.com`, `teams.live.com`).
    Teams,
    /// Cisco Webex.
    Webex,
    /// A conferencing host or path that is not one of the named providers.
    Generic,
}

impl LinkKind {
    /// The stable string form, matching the Swift raw value.
    pub fn as_str(self) -> &'static str {
        match self {
            LinkKind::GoogleMeet => "googleMeet",
            LinkKind::Zoom => "zoom",
            LinkKind::Teams => "teams",
            LinkKind::Webex => "webex",
            LinkKind::Generic => "generic",
        }
    }
}

impl std::fmt::Display for LinkKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where a meeting link was found.
///
/// The declaration order is the merge order: earlier sources win and sort first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LinkSource {
    /// A `conferenceData.entryPoints` entry of type `video`.
    ConferenceMetadata,
    /// The event location field.
    Location,
    /// The event description.
    Description,
}

impl LinkSource {
    /// The stable string form, matching the Swift raw value.
    pub fn as_str(self) -> &'static str {
        match self {
            LinkSource::ConferenceMetadata => "conferenceMetadata",
            LinkSource::Location => "location",
            LinkSource::Description => "description",
        }
    }

    /// Lower is better: conference metadata, then location, then description.
    pub fn rank(self) -> u8 {
        match self {
            LinkSource::ConferenceMetadata => 0,
            LinkSource::Location => 1,
            LinkSource::Description => 2,
        }
    }
}

impl std::fmt::Display for LinkSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One meeting link: a normalised URL with its provider kind and source.
///
/// Construct with [`MeetingLink::new`] so the URL is normalised. Deserialising a
/// stored link keeps the stored string; [`MeetingLink::normalized_url`] still
/// returns the canonical form, so de-duplication stays correct.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingLink {
    /// The join URL. Lower-cased scheme and host; path and query unchanged.
    pub url: String,
    /// The provider bucket.
    pub kind: LinkKind,
    /// Where the link was found.
    pub source: LinkSource,
}

impl MeetingLink {
    /// Build a link from a raw URL, or `None` when it does not parse or has no host.
    pub fn new(raw_url: &str, kind: LinkKind, source: LinkSource) -> Option<Self> {
        let url = normalize_url(raw_url)?;
        Some(Self { url, kind, source })
    }

    /// The canonical form of [`MeetingLink::url`] used for de-duplication and sorting.
    pub fn normalized_url(&self) -> String {
        normalize_url(&self.url).unwrap_or_else(|| self.url.clone())
    }
}

/// Extract every joinable URL from one piece of free text.
///
/// Candidates without a scheme are treated as HTTPS. A candidate that fails to
/// parse, or whose host and path do not look like conferencing, is dropped.
pub fn extract_urls(text: &str, source: LinkSource) -> Vec<MeetingLink> {
    url_candidates(text)
        .into_iter()
        .filter_map(|candidate| {
            let url = normalize_url(&candidate)?;
            let parsed = Url::parse(&url).ok()?;
            let kind = classify(&parsed)?;
            Some(MeetingLink { url, kind, source })
        })
        .collect()
}

/// Whether the text contains at least one joinable URL.
pub fn text_contains_url(text: &str) -> bool {
    !extract_urls(text, LinkSource::Description).is_empty()
}

/// Build the link for one Google `conferenceData` entry point.
///
/// The kind comes from the first URL found in the URI, while the stored URL is
/// the entry point URI itself — the same split the Swift mapper uses.
pub fn conference_link(uri: &str) -> Option<MeetingLink> {
    let kind = extract_urls(uri, LinkSource::ConferenceMetadata)
        .first()?
        .kind;
    MeetingLink::new(uri, kind, LinkSource::ConferenceMetadata)
}

/// Combine all link sources for one event.
///
/// `conference_links` holds the links already built from `conferenceData`
/// (see [`conference_link`]); `location` and `description` are scanned here.
/// The result is de-duplicated by normalised URL, first occurrence winning, and
/// ordered by source rank then URL.
pub fn identify_links(
    conference_links: &[MeetingLink],
    location: Option<&str>,
    description: Option<&str>,
) -> Vec<MeetingLink> {
    let mut links: Vec<MeetingLink> = conference_links.to_vec();
    if let Some(location) = location {
        links.extend(extract_urls(location, LinkSource::Location));
    }
    if let Some(description) = description {
        links.extend(extract_urls(description, LinkSource::Description));
    }
    dedupe(links)
}

/// The URL to open for a meeting: the best link, or `None` when there is none.
///
/// The caller owns the fallback (the Swift launcher falls back to the event's
/// `htmlLink`, then to the Google Calendar web UI).
pub fn join_url(links: &[MeetingLink]) -> Option<&str> {
    links.first().map(|link| link.url.as_str())
}

fn dedupe(links: Vec<MeetingLink>) -> Vec<MeetingLink> {
    let mut seen: Vec<String> = Vec::new();
    let mut result: Vec<MeetingLink> = Vec::new();
    for link in links {
        let key = link.normalized_url();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        result.push(link);
    }
    result.sort_by(|lhs, rhs| {
        lhs.source
            .rank()
            .cmp(&rhs.source.rank())
            .then_with(|| lhs.normalized_url().cmp(&rhs.normalized_url()))
    });
    result
}

/// Hosts that are treated as conferencing infrastructure on their own.
const GENERIC_CONFERENCE_HOSTS: &[&str] = &[
    "meet.google.com",
    "zoom.us",
    "teams.microsoft.com",
    "webex.com",
    "whereby.com",
    "gotomeeting.com",
    "bluejeans.com",
    "chime.aws",
];

/// First host labels that mark a domain as conferencing infrastructure
/// (`meet.company.de`, `video.example.org`).
const CONFERENCE_HOST_LABELS: &[&str] = &[
    "meet",
    "meeting",
    "meetings",
    "video",
    "vc",
    "conference",
    "webinar",
];

/// Exact path segments that mark a link as joinable on an unknown host.
const CONFERENCE_PATH_SEGMENTS: &[&str] = &["join", "meet", "meeting", "meetings"];

fn classify(url: &Url) -> Option<LinkKind> {
    let host = url.host_str()?.to_lowercase();
    if host == "meet.google.com" {
        return Some(LinkKind::GoogleMeet);
    }
    if host_matches(&host, "zoom.us")
        || host_matches(&host, "zoom.com")
        || host_matches(&host, "zoomgov.com")
    {
        return Some(LinkKind::Zoom);
    }
    if host == "teams.microsoft.com" || host == "teams.live.com" {
        return Some(LinkKind::Teams);
    }
    if host.contains("webex.com") {
        return Some(LinkKind::Webex);
    }
    if GENERIC_CONFERENCE_HOSTS
        .iter()
        .any(|domain| host_matches(&host, domain))
    {
        return Some(LinkKind::Generic);
    }
    // Self-hosted conferencing: meet.company.de, video.corp.example.
    if let Some(first_label) = host.split('.').next() {
        if CONFERENCE_HOST_LABELS.contains(&first_label) {
            return Some(LinkKind::Generic);
        }
    }
    // Unknown host: only an exact join/meeting path segment, or a segment that
    // starts with "meeting-", counts. This keeps editorial URLs out.
    let segments: Vec<String> = url
        .path()
        .to_lowercase()
        .split('/')
        .map(str::to_string)
        .collect();
    if segments.iter().any(|segment| {
        CONFERENCE_PATH_SEGMENTS.contains(&segment.as_str()) || segment.starts_with("meeting-")
    }) {
        return Some(LinkKind::Generic);
    }
    None
}

fn host_matches(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{domain}"))
}

/// The character class the Swift extractor's `\w` matches: letters, decimal
/// digits, connector punctuation, marks and join controls.
///
/// `char::is_alphanumeric` covers letters and digits only. A host typed or pasted
/// in decomposed form (NFD) carries combining marks; leaving them out stopped the
/// scan inside the host and emitted a truncated, wrong URL such as
/// `https://meet.bu/` for a decomposed `meet.buro.de`.
fn is_word_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_' || is_combining_mark(character)
}

/// Combining marks and join controls, by block.
///
/// The mark blocks a person can produce cover every script this app is likely to
/// see. A script outside the table still ends a label early, which the module's
/// limits record: the engine carries no Unicode category data.
fn is_combining_mark(character: char) -> bool {
    matches!(character,
        '\u{0300}'..='\u{036f}'     // combining diacritical marks
        | '\u{0483}'..='\u{0489}'   // Cyrillic
        | '\u{0591}'..='\u{05c7}'   // Hebrew
        | '\u{0610}'..='\u{061a}'   // Arabic
        | '\u{064b}'..='\u{065f}'
        | '\u{0670}'
        | '\u{06d6}'..='\u{06ed}'
        | '\u{0711}'..='\u{074a}'   // Syriac
        | '\u{07a6}'..='\u{07b0}'   // Thaana
        | '\u{0900}'..='\u{0903}'   // Devanagari
        | '\u{093a}'..='\u{094f}'
        | '\u{0951}'..='\u{0957}'
        | '\u{0962}'..='\u{0963}'
        | '\u{0981}'..='\u{0983}'   // Bengali
        | '\u{09bc}'..='\u{09cd}'
        | '\u{09d7}'
        | '\u{09e2}'..='\u{09e3}'
        | '\u{0a01}'..='\u{0a03}'   // Gurmukhi
        | '\u{0a3c}'..='\u{0a4d}'
        | '\u{0a51}'
        | '\u{0a70}'..='\u{0a71}'
        | '\u{0a75}'
        | '\u{0a81}'..='\u{0a83}'   // Gujarati
        | '\u{0abc}'..='\u{0acd}'
        | '\u{0ae2}'..='\u{0ae3}'
        | '\u{0b01}'..='\u{0b03}'   // Oriya
        | '\u{0b3c}'..='\u{0b4d}'
        | '\u{0b56}'..='\u{0b57}'
        | '\u{0b62}'..='\u{0b63}'
        | '\u{0b82}'                 // Tamil
        | '\u{0bbe}'..='\u{0bcd}'
        | '\u{0bd7}'
        | '\u{0c00}'..='\u{0c04}'   // Telugu
        | '\u{0c3e}'..='\u{0c56}'
        | '\u{0c62}'..='\u{0c63}'
        | '\u{0c81}'..='\u{0c83}'   // Kannada
        | '\u{0cbc}'..='\u{0cd6}'
        | '\u{0ce2}'..='\u{0ce3}'
        | '\u{0d01}'..='\u{0d03}'   // Malayalam
        | '\u{0d3e}'..='\u{0d4d}'
        | '\u{0d57}'
        | '\u{0d62}'..='\u{0d63}'
        | '\u{0e31}'                 // Thai
        | '\u{0e34}'..='\u{0e3a}'
        | '\u{0e47}'..='\u{0e4e}'
        | '\u{0eb1}'                 // Lao
        | '\u{0eb4}'..='\u{0ebc}'
        | '\u{0ec8}'..='\u{0ecd}'
        | '\u{0f18}'..='\u{0f19}'   // Tibetan
        | '\u{0f35}'
        | '\u{0f37}'
        | '\u{0f39}'
        | '\u{0f71}'..='\u{0f84}'
        | '\u{0f86}'..='\u{0f87}'
        | '\u{0f8d}'..='\u{0fbc}'
        | '\u{0fc6}'
        | '\u{102b}'..='\u{103e}'   // Myanmar
        | '\u{1056}'..='\u{1059}'
        | '\u{105e}'..='\u{1060}'
        | '\u{1062}'..='\u{1064}'
        | '\u{1067}'..='\u{106d}'
        | '\u{1071}'..='\u{1074}'
        | '\u{1082}'..='\u{108d}'
        | '\u{108f}'
        | '\u{109a}'..='\u{109d}'
        | '\u{135d}'..='\u{135f}'
        | '\u{1712}'..='\u{1714}'
        | '\u{1732}'..='\u{1734}'
        | '\u{1752}'..='\u{1753}'
        | '\u{1772}'..='\u{1773}'
        | '\u{17b4}'..='\u{17d3}'
        | '\u{17dd}'
        | '\u{180b}'..='\u{180d}'   // Mongolian
        | '\u{18a9}'
        | '\u{1ab0}'..='\u{1aff}'   // combining marks extended
        | '\u{1dc0}'..='\u{1dff}'   // combining diacriticals supplement
        | '\u{200c}'..='\u{200d}'   // join controls
        | '\u{20d0}'..='\u{20f0}'   // combining marks for symbols
        | '\u{2cef}'..='\u{2cf1}'
        | '\u{2d7f}'
        | '\u{302a}'..='\u{302f}'
        | '\u{a66f}'..='\u{a672}'
        | '\u{a674}'..='\u{a67d}'
        | '\u{a69e}'..='\u{a69f}'
        | '\u{a6f0}'..='\u{a6f1}'
        | '\u{a802}'
        | '\u{a806}'
        | '\u{a80b}'
        | '\u{a823}'..='\u{a827}'
        | '\u{a880}'..='\u{a881}'
        | '\u{a8b4}'..='\u{a8c5}'
        | '\u{a8e0}'..='\u{a8f1}'
        | '\u{a926}'..='\u{a92d}'
        | '\u{a947}'..='\u{a953}'
        | '\u{a980}'..='\u{a983}'
        | '\u{a9b3}'..='\u{a9c0}'
        | '\u{a9e5}'
        | '\u{aa29}'..='\u{aa36}'
        | '\u{aa43}'
        | '\u{aa4c}'..='\u{aa4d}'
        | '\u{aa7b}'..='\u{aa7d}'
        | '\u{aab0}'
        | '\u{aab2}'..='\u{aab4}'
        | '\u{aab7}'..='\u{aab8}'
        | '\u{aabe}'..='\u{aabf}'
        | '\u{aac1}'
        | '\u{aaeb}'..='\u{aaef}'
        | '\u{aaf5}'..='\u{aaf6}'
        | '\u{abe3}'..='\u{abea}'
        | '\u{abec}'..='\u{abed}'
        | '\u{fb1e}'
        | '\u{fe00}'..='\u{fe0f}'   // variation selectors
        | '\u{fe20}'..='\u{fe2f}'   // combining half marks
        | '\u{101fd}'
        | '\u{102e0}'
        | '\u{10376}'..='\u{1037a}'
        | '\u{10a01}'..='\u{10a0f}'
        | '\u{10a38}'..='\u{10a3f}'
        | '\u{10ae5}'..='\u{10ae6}'
        | '\u{1d165}'..='\u{1d169}'
        | '\u{1d16d}'..='\u{1d172}'
        | '\u{1d17b}'..='\u{1d182}'
        | '\u{1d185}'..='\u{1d18b}'
        | '\u{1d1aa}'..='\u{1d1ad}'
        | '\u{1d242}'..='\u{1d244}'
        | '\u{e0100}'..='\u{e01ef}' // variation selectors supplement
    )
}

/// Length in bytes of the leading `[\w-]+` run.
fn word_run_len(text: &str) -> usize {
    let mut len = 0;
    for character in text.chars() {
        if is_word_char(character) || character == '-' {
            len += character.len_utf8();
        } else {
            break;
        }
    }
    len
}

/// Number of leading ASCII letters, capped at the regex bound of 24.
fn ascii_letter_run_len(text: &str) -> usize {
    text.chars()
        .take_while(|character| character.is_ascii_alphabetic())
        .count()
}

fn strip_prefix_ignore_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&text[prefix.len()..])
    } else {
        None
    }
}

/// Length in bytes of the match at the start of `text`, if the candidate
/// pattern matches there.
///
/// The pattern is
/// `((?:https?://)?(?:[\w-]+\.)+[a-z]{2,24}(?:/[^\s<>"']*)?)` with the
/// case-insensitive flag. The label group is greedy and backtracks when the
/// final letters cannot fill a two-letter TLD, which is why `www.example.c`
/// yields `www.example`.
fn candidate_len(text: &str) -> Option<usize> {
    let after_scheme = strip_prefix_ignore_ascii_case(text, "https://")
        .or_else(|| strip_prefix_ignore_ascii_case(text, "http://"));
    let mut cursor = match after_scheme {
        Some(rest) => text.len() - rest.len(),
        None => 0,
    };

    // Every position just past a `label.` boundary, in match order.
    let mut label_ends: Vec<usize> = Vec::new();
    loop {
        let run = word_run_len(&text[cursor..]);
        if run == 0 {
            break;
        }
        let dot = cursor + run;
        if text[dot..].starts_with('.') {
            cursor = dot + 1;
            label_ends.push(cursor);
        } else {
            break;
        }
    }

    // Greedy label group: try the most labels first, then back off.
    for &tld_start in label_ends.iter().rev() {
        let letters = ascii_letter_run_len(&text[tld_start..]);
        let take = letters.min(24);
        if take < 2 {
            continue;
        }
        let mut end = tld_start + take;
        if text[end..].starts_with('/') {
            end += 1;
            for character in text[end..].chars() {
                if character.is_whitespace() || matches!(character, '<' | '>' | '"' | '\'') {
                    break;
                }
                end += character.len_utf8();
            }
        }
        return Some(end);
    }
    None
}

fn url_candidates(text: &str) -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    let mut index = 0;
    let mut previous_is_word = false;
    // `get` keeps every slice on a character boundary: an index that cannot be
    // sliced ends the scan instead of panicking.
    while let Some(rest) = text.get(index..) {
        let Some(first) = rest.chars().next() else {
            break;
        };
        // The leading `\b` needs a non-word character (or start) on the left
        // and a word character on the right.
        if !previous_is_word && is_word_char(first) {
            if let Some(len) = candidate_len(rest) {
                if let Some(candidate_text) = rest.get(..len) {
                    let candidate = candidate_text
                        .trim_matches(|character| matches!(character, '.' | ',' | ')' | ';' | ']'));
                    if !candidate.is_empty() {
                        candidates.push(candidate.to_string());
                    }
                }
                index += len;
                previous_is_word = text
                    .get(..index)
                    .and_then(|before| before.chars().next_back())
                    .is_some_and(is_word_char);
                continue;
            }
        }
        previous_is_word = is_word_char(first);
        index += first.len_utf8();
    }
    candidates
}

/// Normalise an absolute web URL: add HTTPS when no scheme is given and
/// lower-case the scheme and host.
///
/// Used for Google's `htmlLink`, which is stored but never classified as a
/// join URL. Returns `None` when the value does not parse or has no host.
pub fn normalize_web_url(raw: &str) -> Option<String> {
    normalize_url(raw)
}

/// Normalise a candidate URL the way Swift's `URLComponents` round-trip does:
/// add HTTPS when no scheme is given, lower-case the scheme and host.
fn normalize_url(candidate: &str) -> Option<String> {
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        return None;
    }
    let has_http = strip_prefix_ignore_ascii_case(trimmed, "http://").is_some();
    let has_https = strip_prefix_ignore_ascii_case(trimmed, "https://").is_some();
    let with_scheme = if has_http || has_https {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let url = Url::parse(&with_scheme).ok()?;
    if url.host_str().is_none_or(str::is_empty) {
        return None;
    }
    Some(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> Vec<LinkKind> {
        extract_urls(text, LinkSource::Description)
            .into_iter()
            .map(|link| link.kind)
            .collect()
    }

    #[test]
    fn extracts_google_meet_from_location_text() {
        let links = extract_urls("meet.google.com/abc-defg-hij", LinkSource::Location);

        assert_eq!(links.len(), 1);
        assert_eq!(links[0].kind, LinkKind::GoogleMeet);
        assert_eq!(links[0].url, "https://meet.google.com/abc-defg-hij");
        assert_eq!(links[0].source, LinkSource::Location);
    }

    #[test]
    fn extracts_known_providers() {
        let text = "\
            https://company.zoom.us/j/123\n\
            https://teams.microsoft.com/l/meetup-join/abc\n\
            https://example.webex.com/meet/room\n\
            https://whereby.com/team-room\n";

        // Text order, because `extract_urls` does not sort.
        assert_eq!(
            kinds(text),
            vec![
                LinkKind::Zoom,
                LinkKind::Teams,
                LinkKind::Webex,
                LinkKind::Generic
            ]
        );
    }

    #[test]
    fn ignores_malformed_and_non_conferencing_links() {
        let text = "Read https://example.com/docs and malformed https://";

        assert!(kinds(text).is_empty());
        assert!(!text_contains_url(text));
    }

    #[test]
    fn conference_metadata_sorts_before_description() {
        let metadata = conference_link("https://meet.google.com/meta-link").expect("metadata link");
        let links = identify_links(
            std::slice::from_ref(&metadata),
            None,
            Some("https://zoom.us/j/123"),
        );

        assert_eq!(links.len(), 2);
        assert_eq!(links[0].source, LinkSource::ConferenceMetadata);
        assert_eq!(links[0].url, "https://meet.google.com/meta-link");
        assert_eq!(join_url(&links), Some("https://meet.google.com/meta-link"));
    }

    #[test]
    fn covers_additional_provider_hosts() {
        let text = "\
            https://teams.live.com/meet/12345\n\
            https://zoomgov.com/j/456\n\
            https://acme.zoom.com/j/789\n\
            https://meet.company.de/room/standup\n";
        let found = extract_urls(text, LinkSource::Description);
        let kind_by_host = |host: &str| {
            found
                .iter()
                .find(|link| Url::parse(&link.url).unwrap().host_str() == Some(host))
                .map(|link| link.kind)
        };

        assert_eq!(kind_by_host("teams.live.com"), Some(LinkKind::Teams));
        assert_eq!(kind_by_host("zoomgov.com"), Some(LinkKind::Zoom));
        assert_eq!(kind_by_host("acme.zoom.com"), Some(LinkKind::Zoom));
        assert_eq!(kind_by_host("meet.company.de"), Some(LinkKind::Generic));
    }

    #[test]
    fn path_heuristic_avoids_editorial_false_positives() {
        let text = "Prep notes: https://blog.example.com/posts/why-meetings-suck \
                    and https://example.com/join-our-newsletter";

        assert!(kinds(text).is_empty());
    }

    #[test]
    fn exact_join_segments_still_count_on_unknown_hosts() {
        assert_eq!(
            kinds("https://rooms.example.com/meeting/standup"),
            vec![LinkKind::Generic]
        );
        assert_eq!(
            kinds("https://rooms.example.com/meeting-quarterly"),
            vec![LinkKind::Generic]
        );
        assert_eq!(
            kinds("https://rooms.example.com/join/42"),
            vec![LinkKind::Generic]
        );
    }

    #[test]
    fn deduplicates_across_sources_and_keeps_the_earlier_source() {
        let location = Some("meet.google.com/abc-defg-hij");
        let description = Some("Join: https://meet.google.com/abc-defg-hij and see the notes.");

        let links = identify_links(&[], location, description);

        assert_eq!(links.len(), 1);
        assert_eq!(links[0].source, LinkSource::Location);
    }

    #[test]
    fn trims_trailing_punctuation_and_ignores_quoted_urls() {
        let text = "Join (meet.google.com/abc), then https://zoom.us/j/1; or \"https://teams.microsoft.com/l/meetup-join/x\".";
        let found = extract_urls(text, LinkSource::Description);
        let urls: Vec<&str> = found.iter().map(|link| link.url.as_str()).collect();

        // Text order, because `extract_urls` does not sort.
        assert_eq!(
            urls,
            vec![
                "https://meet.google.com/abc",
                "https://zoom.us/j/1",
                "https://teams.microsoft.com/l/meetup-join/x",
            ]
        );
    }

    #[test]
    fn identify_links_orders_by_source_then_normalised_url() {
        let text = "https://zoom.us/j/1 https://meet.google.com/abc https://teams.microsoft.com/l/meetup-join/x";

        let links = identify_links(&[], None, Some(text));
        let urls: Vec<&str> = links.iter().map(|link| link.url.as_str()).collect();

        assert_eq!(
            urls,
            vec![
                "https://meet.google.com/abc",
                "https://teams.microsoft.com/l/meetup-join/x",
                "https://zoom.us/j/1",
            ]
        );
    }

    #[test]
    fn lowercases_scheme_and_host_but_keeps_the_path() {
        let links = extract_urls("HTTPS://Meet.Google.COM/Abc-Def", LinkSource::Description);

        assert_eq!(links.len(), 1);
        assert_eq!(links[0].url, "https://meet.google.com/Abc-Def");
        assert_eq!(links[0].normalized_url(), "https://meet.google.com/Abc-Def");
    }

    #[test]
    fn word_boundary_keeps_embedded_scheme_out_of_the_match() {
        // `\b` fails before `h` because `x` is a word character, so the match
        // starts at the host instead.
        let links = extract_urls("xhttps://meet.google.com/abc", LinkSource::Description);

        assert_eq!(links.len(), 1);
        assert_eq!(links[0].url, "https://meet.google.com/abc");
    }

    #[test]
    fn two_letter_tld_backtracks_to_a_shorter_candidate() {
        // Greedy labels would leave only "c" for the TLD; the regex backs off
        // and matches "www.example", which then has no joinable host or path.
        assert!(kinds("www.example.c").is_empty());
    }

    #[test]
    fn unknown_hosts_without_a_joinable_path_are_not_links() {
        assert!(kinds("https://example.com/docs/2026-plan").is_empty());
        assert!(kinds("https://app.notion.com/p/1234").is_empty());
    }

    #[test]
    fn join_url_is_none_without_links() {
        assert_eq!(join_url(&[]), None);
    }

    #[test]
    fn webex_host_containment_quirk_is_preserved() {
        // Swift tests `host.contains("webex.com")`, so a hostile host matches.
        // Keeping the quirk makes the port agree with the Swift oracle.
        assert_eq!(
            kinds("https://webex.com.example.net/room"),
            vec![LinkKind::Webex]
        );
    }

    #[test]
    fn conference_link_requires_a_classifiable_uri() {
        assert!(conference_link("https://meet.google.com/abc-defg-hij").is_some());
        assert!(conference_link("https://example.com/docs").is_none());
        assert!(conference_link("not a url").is_none());
    }

    #[test]
    fn a_decomposed_host_reaches_the_same_link_as_the_composed_one() {
        // A host pasted in decomposed form (NFD) carries combining marks. ICU's
        // `\w`, which the Swift extractor scans with, includes marks, so both forms
        // must produce one link to the same puny-coded host.
        let composed = extract_urls("meet.büro.de/room", LinkSource::Description);
        let decomposed = extract_urls("meet.bu\u{308}ro.de/room", LinkSource::Description);

        assert_eq!(composed.len(), 1);
        assert_eq!(decomposed, composed);
        assert!(decomposed[0].url.ends_with("/room"));
    }

    #[test]
    fn scanning_stays_on_character_boundaries_around_unicode_text() {
        // The scanner walks bytes, so every step must land on a character
        // boundary. No input may panic, invent a host by cutting a word in half,
        // or return something that is not an absolute URL.
        for text in [
            "cafe\u{301}.com/join/x",
            "meet.bu\u{308}ro.de/room",
            "meet.güro.de/room",
            "日本語 meet.google.com/abc 日本語",
            "🎉meet.google.com/abc🎉",
            "meet.google.com/abc\u{301}",
            "\u{0}meet.google.com/abc",
            "ｈｔｔｐｓ：／／meet.google.com/abc",
        ] {
            for link in extract_urls(text, LinkSource::Description) {
                let parsed = Url::parse(&link.url).unwrap_or_else(|error| {
                    panic!(
                        "{text:?} produced {} which does not parse: {error}",
                        link.url
                    )
                });
                assert!(
                    parsed.host_str().is_some(),
                    "{text:?} produced a link without a host: {}",
                    link.url
                );
                assert_ne!(
                    parsed.host_str(),
                    Some("meet.bu"),
                    "{text:?} truncated the host of a decomposed name"
                );
            }
        }
    }

    #[test]
    fn stored_link_keys_stay_canonical_after_deserialisation() {
        let link: MeetingLink = serde_json::from_str(
            r#"{"url":"HTTPS://Meet.Google.COM/Abc","kind":"googleMeet","source":"location"}"#,
        )
        .expect("stored link");

        assert_eq!(link.normalized_url(), "https://meet.google.com/Abc");
    }
}

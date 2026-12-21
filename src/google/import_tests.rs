//! Synthetic contract tests for importing a downloaded Google desktop OAuth client file.
//!
//! The importer is a trust boundary: the file arrives from outside the app, and its one
//! usable output is a `Config`. Every fixture here is synthetic - a project number that
//! exists nowhere, a secret that is not a credential, and `.invalid` hostnames. A
//! rejection is `Error::Configuration` and carries no detail, so the secret never reaches
//! a message, a log or an assertion failure; the secret comparisons below use booleans
//! with fixed messages for the same reason.

use super::*;

/// A standard-shaped desktop client id with a synthetic project number.
const CLIENT_ID: &str = "107294857392-4h7k2m9p1q3r5s8t0v6w2x4y6z.apps.googleusercontent.com";
/// A placeholder secret. It is not a credential and must never be rendered.
const CLIENT_SECRET: &str = "synthetic-desktop-client-secret";
/// The largest accepted document, in bytes.
const SIZE_LIMIT: usize = 64 * 1024;

// -- fixtures -----------------------------------------------------------------------------

/// A JSON string literal. Every fixture value is plain ASCII, so no escaping is needed.
fn quoted(value: &str) -> String {
    format!("\"{value}\"")
}

/// A file whose `installed` members are the given raw JSON values.
fn document(client_id: &str, client_secret: &str) -> String {
    format!(r#"{{"installed":{{"client_id":{client_id},"client_secret":{client_secret}}}}}"#)
}

fn minimal() -> String {
    document(&quoted(CLIENT_ID), &quoted(CLIENT_SECRET))
}

fn accepted(label: &str, input: &[u8]) -> Config {
    match import_desktop_json(input) {
        Ok(config) => config,
        Err(error) => panic!("{label}: expected acceptance, got {error:?}"),
    }
}

fn rejected(label: &str, input: &[u8]) {
    assert_eq!(
        import_desktop_json(input).err(),
        Some(Error::Configuration),
        "{label}: expected a configuration rejection"
    );
}

fn id_is(config: &Config, expected: &str) {
    assert_eq!(config.client_id(), expected, "imported client id");
}

/// Compares the stored secret without rendering either value in a failure.
fn secret_matches(config: &Config, expected: &str) {
    assert!(
        config.client_secret.as_deref() == Some(expected),
        "the stored secret does not match the fixture"
    );
}

fn secret_is_nonblank(config: &Config) {
    assert!(
        config
            .client_secret
            .as_deref()
            .is_some_and(|secret| !secret.trim().is_empty()),
        "an accepted file keeps a present, nonblank secret"
    );
}

// -- acceptance ---------------------------------------------------------------------------

#[test]
fn a_minimal_desktop_file_is_accepted() {
    let config = accepted("minimal file", minimal().as_bytes());

    id_is(&config, CLIENT_ID);
    secret_matches(&config, CLIENT_SECRET);
}

#[test]
fn client_id_returns_the_imported_identifier() {
    let config = accepted("minimal file", minimal().as_bytes());

    assert_eq!(
        config.client_id(),
        CLIENT_ID,
        "the accessor returns the identifier the file declared"
    );
}

#[test]
fn console_metadata_is_optional_and_tolerated() {
    let input = format!(
        r#"{{
  "installed": {{
    "client_id": "{CLIENT_ID}",
    "client_secret": "{CLIENT_SECRET}",
    "project_id": "synthetic-project",
    "auth_uri": "https://accounts.google.com/o/oauth2/auth",
    "token_uri": "https://oauth2.googleapis.com/token",
    "auth_provider_x509_cert_url": "https://www.googleapis.com/oauth2/v1/certs",
    "redirect_uris": ["http://localhost"]
  }}
}}"#
    );
    let config = accepted("console metadata", input.as_bytes());

    id_is(&config, CLIENT_ID);
    secret_matches(&config, CLIENT_SECRET);
}

#[test]
fn a_file_cannot_choose_the_authorization_or_token_endpoint() {
    let input = format!(
        r#"{{"installed":{{"client_id":"{CLIENT_ID}","client_secret":"{CLIENT_SECRET}","auth_uri":"https://not-google.invalid/authorize","token_uri":"https://not-google.invalid/token"}}}}"#
    );
    rejected("custom endpoints", input.as_bytes());
}

#[test]
fn an_escaped_key_is_the_same_member() {
    // Escapes are JSON spelling, not different names, so they must be decoded.
    let input = format!(
        r#"{{"inst\u0061lled":{{"client\u005fid":"{CLIENT_ID}","client_secret":"{CLIENT_SECRET}"}}}}"#
    );
    let config = accepted("escaped member names", input.as_bytes());

    id_is(&config, CLIENT_ID);
    secret_matches(&config, CLIENT_SECRET);
}

#[test]
fn a_padded_secret_is_rejected() {
    let secret = format!("  {CLIENT_SECRET}  ");
    let input = document(&quoted(CLIENT_ID), &quoted(&secret));
    rejected("padded secret", input.as_bytes());
}

#[test]
fn metadata_must_be_unambiguous_and_within_the_desktop_schema() {
    for fields in [
        r#""project_id":"one","project\u005fid":"two""#,
        r#""token_uri":"https://other.invalid/token""#,
        r#""auth_uri":"https://other.invalid/auth""#,
        r#""auth_provider_x509_cert_url":"https://other.invalid/certs""#,
        r#""redirect_uris":["https://other.invalid"]"#,
        r#""redirect_uris":["http://localhost","http://localhost"]"#,
        r#""project_id":null"#,
        r#""type":"service_account""#,
        r#""universe_domain":"googleapis.com""#,
    ] {
        let input = format!(
            r#"{{"installed":{{"client_id":"{CLIENT_ID}","client_secret":"{CLIENT_SECRET}",{fields}}}}}"#
        );
        rejected("metadata", input.as_bytes());
    }
    let array = format!(r#"{{"installed":["{CLIENT_ID}","{CLIENT_SECRET}"]}}"#);
    rejected("positional client", array.as_bytes());
    rejected(
        "service account",
        br#"{"type":"service_account","project_id":"fixture"}"#,
    );
    rejected(
        "oversized secret",
        document(&quoted(CLIENT_ID), &quoted(&"s".repeat(4097))).as_bytes(),
    );
}

// -- client type --------------------------------------------------------------------------

#[test]
fn a_web_client_is_rejected() {
    // A web client id has the same shape. Only the declared type distinguishes it.
    let input = format!(
        r#"{{"web":{{"client_id":"{CLIENT_ID}","client_secret":"{CLIENT_SECRET}","auth_uri":"https://accounts.google.com/o/oauth2/auth","token_uri":"https://oauth2.googleapis.com/token"}}}}"#
    );

    rejected("web client", input.as_bytes());
}

#[test]
fn a_service_client_is_rejected() {
    let input =
        format!(r#"{{"service":{{"client_id":"{CLIENT_ID}","client_secret":"{CLIENT_SECRET}"}}}}"#);

    rejected("service client", input.as_bytes());
}

#[test]
fn both_client_types_are_ambiguous() {
    let body = format!(r#"{{"client_id":"{CLIENT_ID}","client_secret":"{CLIENT_SECRET}"}}"#);
    let input = format!(r#"{{"installed":{body},"web":{body}}}"#);

    rejected("installed and web", input.as_bytes());
}

// -- client id ----------------------------------------------------------------------------

#[test]
fn a_missing_client_id_is_rejected() {
    let input = format!(r#"{{"installed":{{"client_secret":"{CLIENT_SECRET}"}}}}"#);

    rejected("no client id", input.as_bytes());
}

#[test]
fn a_non_string_client_id_is_rejected() {
    for value in ["123456789", "null", "true", "[]", "{}"] {
        let input = document(value, &quoted(CLIENT_SECRET));
        rejected("non-string client id", input.as_bytes());
    }
}

#[test]
fn a_nonstandard_client_id_is_rejected() {
    for id in [
        "",
        "   ",
        "apps.googleusercontent.com",
        "107294857392.apps.googleusercontent.com",
        "107294857392-.apps.googleusercontent.com",
        "project-4h7k2m9p1q3r5s8t0v6w2x4y6z.apps.googleusercontent.com",
        "107294857392-4h7k2m9p1q3r5s8t0v6w2x4y6z.apps.googleusercontent.com.evil.invalid",
        "107294857392-4h7k2m9p.apps.googleusercontent.com/",
        "107294857392-4h7k 2m9p.apps.googleusercontent.com",
    ] {
        let input = document(&quoted(id), &quoted(CLIENT_SECRET));

        rejected("nonstandard client id", input.as_bytes());
    }
}

// -- client secret ------------------------------------------------------------------------

#[test]
fn a_missing_client_secret_is_rejected() {
    let input = format!(r#"{{"installed":{{"client_id":"{CLIENT_ID}"}}}}"#);

    rejected("no client secret", input.as_bytes());
}

#[test]
fn a_blank_client_secret_is_rejected() {
    for blank in ["", "   ", "\n\t"] {
        let input = document(&quoted(CLIENT_ID), &quoted(blank));

        rejected("blank client secret", input.as_bytes());
    }
}

#[test]
fn a_non_string_client_secret_is_rejected() {
    for value in ["null", "0", "false", "[]", "{}"] {
        let input = document(&quoted(CLIENT_ID), value);

        rejected("non-string client secret", input.as_bytes());
    }
}

// -- duplicate members --------------------------------------------------------------------

#[test]
fn a_duplicate_client_id_is_rejected() {
    // A last-wins parser silently swaps the credential, whether or not the values match.
    for second in [
        CLIENT_ID,
        "107294857392-aaaaaaaaaaaaaaaaaaaaaaa.apps.googleusercontent.com",
    ] {
        let input = format!(
            r#"{{"installed":{{"client_id":"{CLIENT_ID}","client_id":"{second}","client_secret":"{CLIENT_SECRET}"}}}}"#
        );

        rejected("duplicate client id", input.as_bytes());
    }
}

#[test]
fn a_duplicate_client_secret_is_rejected() {
    let input = format!(
        r#"{{"installed":{{"client_id":"{CLIENT_ID}","client_secret":"{CLIENT_SECRET}","client_secret":"synthetic-second-secret"}}}}"#
    );

    rejected("duplicate client secret", input.as_bytes());
}

#[test]
fn a_duplicate_installed_member_is_rejected() {
    let body = format!(r#"{{"client_id":"{CLIENT_ID}","client_secret":"{CLIENT_SECRET}"}}"#);
    let input = format!(r#"{{"installed":{body},"installed":{body}}}"#);

    rejected("duplicate installed member", input.as_bytes());
}

#[test]
fn escaped_duplicate_members_are_rejected() {
    // A raw text scan misses these: both spellings decode to the same member name.
    let body = format!(r#"{{"client_id":"{CLIENT_ID}","client_secret":"{CLIENT_SECRET}"}}"#);
    let top_level = format!(r#"{{"inst\u0061lled":{body},"installed":{body}}}"#);
    let nested = format!(
        r#"{{"installed":{{"client\u005fid":"{CLIENT_ID}","client_id":"{CLIENT_ID}","client_secret":"{CLIENT_SECRET}"}}}}"#
    );

    rejected("escaped top-level duplicate", top_level.as_bytes());
    rejected("escaped nested duplicate", nested.as_bytes());
}

// -- malformed documents ------------------------------------------------------------------

#[test]
fn malformed_documents_are_rejected() {
    let valid = minimal();
    let cases: [(&str, Vec<u8>); 13] = [
        ("empty input", Vec::new()),
        ("whitespace only", b" \n\t\r\n".to_vec()),
        ("not JSON", b"installed = desktop".to_vec()),
        ("scalar string", b"\"installed\"".to_vec()),
        ("JSON null", b"null".to_vec()),
        ("top-level array", b"[]".to_vec()),
        ("no client type", b"{}".to_vec()),
        (
            "installed is a string",
            br#"{"installed":"desktop"}"#.to_vec(),
        ),
        ("installed is null", br#"{"installed":null}"#.to_vec()),
        ("invalid UTF-8", b"{\"installed\":\"\xff\"}".to_vec()),
        ("trailing data", format!("{valid} trailing").into_bytes()),
        ("two documents", format!("{valid}{valid}").into_bytes()),
        (
            "JSON comment",
            format!("// exported from the console\n{valid}").into_bytes(),
        ),
    ];

    for (label, input) in cases {
        rejected(label, &input);
    }
}

// -- size and resource limits -------------------------------------------------------------

/// Pad with JSON whitespace so file and credential limits are independent.
fn document_of_size(total: usize) -> Vec<u8> {
    let mut input = minimal().into_bytes();
    input.resize(total, b' ');
    input
}

#[test]
fn a_file_at_the_size_limit_is_accepted() {
    let input = document_of_size(SIZE_LIMIT);
    let config = accepted("at the limit", &input);

    id_is(&config, CLIENT_ID);
    secret_is_nonblank(&config);
}

#[test]
fn a_file_over_the_size_limit_is_rejected() {
    for total in [SIZE_LIMIT + 1, SIZE_LIMIT * 16] {
        let input = document_of_size(total);

        rejected("over the limit", &input);
    }
}

#[test]
fn deep_nesting_is_rejected_without_exhausting_the_stack() {
    // Well inside the size limit, but deeper than the parser's recursion budget.
    let input = format!(
        r#"{{"installed":{}{}}}"#,
        "[".repeat(20_000),
        "]".repeat(20_000)
    );

    rejected("20 000 nested arrays", input.as_bytes());
}

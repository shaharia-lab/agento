//! The integration reads and every integration write that is not an OAuth
//! flow, a webhook registration or WhatsApp: `GET /api/integrations`,
//! `GET|PUT|DELETE /api/integrations/{id}`,
//! `GET /api/integrations/available-tools`,
//! `GET|POST /api/integrations/{id}/triggers`,
//! `PUT|DELETE /api/integrations/{id}/triggers/{rid}` and
//! `POST /api/integrations`.
//!
//! Mirrors `handleListIntegrations`, `handleGetIntegration`,
//! `handleAvailableTools`, `handleCreateIntegration`,
//! `handleUpdateIntegration`, `handleDeleteIntegration`
//! (`internal/api/integrations.go`) and the trigger-rule handlers
//! (`internal/api/trigger_rules.go`) over `SQLiteIntegrationStore` and
//! `SQLiteTriggerStore`.
//!
//! ## Which writes moved, and the rule that decided it (#277, #311)
//!
//! A route moves only when Rust reproduces **every** effect it has, and the
//! integration writes split cleanly on that test:
//!
//! - `PUT /api/integrations/{id}` calls `registry.Reload(id)` and `DELETE`
//!   calls `registry.Stop(id)` — they restart the **live in-process MCP
//!   server**. #277 left both with Go because Rust had none to restart, and a
//!   native write would have persisted the row while the sidecar kept serving
//!   the old config: an integration still using a token the user just revoked,
//!   with a 200 saying it worked. #311 did not solve that by adding a second
//!   registry — it moved the *ownership*. The sidecar now runs with
//!   `AGENTO_INTEGRATIONS=off:<types>` and [`registry`] is the only
//!   implementation for the types named there, which is #289's flip applied a
//!   second time — per type rather than per process, because a starter is not
//!   always a pure MCP-server constructor. See `registry::HOSTED_TYPES`.
//! - `POST /api/integrations` needed none of that: `Create` touches no registry
//!   at all. That was verified against the whole of `integrationService.Create`
//!   rather than inferred from its siblings, which is the point — `Create` and
//!   `Update` look alike and differ exactly here.
//! - The trigger-rule writes are safe for a third reason: the dispatcher calls
//!   `ListRules` **per inbound message** (`internal/trigger/dispatcher.go`), so
//!   there is no cached rule set for a native write to leave stale.
//!
//! ## The writes that handle a secret, and the one that does not read one
//!
//! Everything below the "Secrets" note is about never *reading* credentials.
//! That cannot hold for a create, because the caller supplies them in the
//! request body and they have to reach the column. So `create` carries them as
//! a borrowed `RawValue` from decode to `INSERT`, and the response is still
//! built from [`ScrubbedIntegration`], which has no field to leak them through.
//! [`update`] does the same on the way in — and on the way *out* it keeps the
//! rule intact by rewriting `auth` **from itself in SQL**, so the token it
//! preserves is never a value this process holds.
//!
//! Reading a credential is [`registry`]'s job and is deliberately in a different
//! file. It has its own projection, it derives neither `Serialize` nor `Debug`,
//! and nothing that builds a response can reach it.
//!
//! **That guarantee is not local to this module.** It also depends on
//! `writes::decode_body` deserializing from the request's *original bytes*
//! rather than from the `serde_json::Value` it shape-checks with — going
//! through the `Value` sorts keys and respells numbers, so the captured
//! `RawValue` would be a re-serialization and Go's verbatim column would
//! differ on every blob with more than one key. `decode_body` has its own test
//! for this; the one here asserts the stored bytes end to end. Both use a
//! multi-key blob deliberately: a single-key one is a fixed point of the broken
//! round trip and proves nothing.
//!
//! ## Secrets
//!
//! `integrations.credentials` and `integrations.auth` hold **plaintext
//! secrets** — OAuth refresh tokens, bot tokens, API keys. `scrubIntegration`
//! drops both from every response, and the port goes one better: `auth` is
//! reduced to a boolean *in SQL* (`authenticated`) and `credentials` yields
//! nothing but a value from a fixed allowlist, so no secret ever exists in this
//! process. A field that is not read cannot be echoed back by a later edit that
//! adds a key to the response.
//!
//! That column was selected by nothing at all until #513, and the exception it
//! needed is the shape to copy rather than to widen. The Integrations editor
//! cannot reopen on the auth method the user chose without knowing which one it
//! was, and guessing it from the provider's first mode is the defect #513
//! names. So the *discriminator* is read — and read the way an allowlist reads,
//! comparing against three literals inside SQLite (`auth_mode_sql`), so the
//! question "can a stored secret reach the wire through this?" is answered by
//! the query rather than by trusting every future caller. `update` validates
//! nothing, so a `PUT` really can store an arbitrary string under that key;
//! what it cannot do is get it back out.
//!
//! That is also why the response types here are hand-written rather than
//! derived from a row struct: a row struct would carry the secret as a field
//! and rely on `skip_serializing` to keep it off the wire, which is one
//! attribute away from a leak.
//!
//! ## What is not ported, and why
//!
//! - **`GET /{id}/auth/status`** consults `integrationService.oauthFlows`, an
//!   in-memory map of *in-progress* OAuth flows. It answers from the stored
//!   token only when no flow is running, so a native reader would report the
//!   pre-flow answer in exactly the window the endpoint exists for — while the
//!   user is completing a consent screen.
//! - **`GET /{id}/whatsapp/*`** is not ported at all: WhatsApp is dropped from
//!   the desktop app by decision (`whatsmeow` has no Rust equivalent), so these
//!   routes must keep answering exactly as the sidecar answers them. As of
//!   #273 the desktop UI no longer calls them, so they are unreachable rather
//!   than merely unported. They stay unclaimed, so they answer the unrouted
//!   404 and can simply be deleted.
//!
//! ## A `whatsapp` row is data, not a type this code knows
//!
//! Dropping the integration does **not** mean filtering it out here. Nothing in
//! this module models an integration type: `type` is a `String` read verbatim,
//! and `available_tools` selects on `enabled`/`authenticated` alone. That is
//! deliberate on both counts.
//!
//! - A user who paired WhatsApp under the Go server has a row. Skipping it
//!   would delete history from the list, which is not what "unavailable" means;
//!   the UI renders it from the stored fields and explains itself instead
//!   (`unavailableCopy` in `views/integrations/catalog.ts`).
//! - Filtering it out of `available-tools` would also be a **parity
//!   regression**. Go's handler is type-agnostic, so a suppressed row is a
//!   byte-level divergence on an endpoint whose bar is byte-identical JSON.
//!   Agents whose allowlists name WhatsApp tools keep those entries, and while
//!   the sidecar is bundled those tools still resolve — agent execution is
//!   phase 5 and `cmd/web.go` registers the `whatsapp` starter in the binary
//!   the app ships. They stop resolving when the sidecar goes.
//!
//! ## Go's own response is not order-stable here
//!
//! `AvailableTools` ranges `cfg.Services`, a Go **map**, so two services of one
//! integration come out in either order between requests. This collects into a
//! `BTreeMap` and is therefore reproducible — strictly better, but it matches
//! only one of the orderings Go produces, which is why the live parity suite
//! re-asks. See "Go itself is not always byte-stable" in `desktop/CLAUDE.md`.

/// The GitHub integration's in-process MCP server (#312).
///
/// A submodule of a `.rs` module file rather than a sibling, which is the least
/// disruptive of the two layouts: `native/integrations.rs` stays exactly where
/// it is and keeps its history, and `native/integrations/github/` is where the
/// six ports (#312–#317) collect. The alternative — moving this file to
/// `native/integrations/mod.rs` — is a rename of a 1,400-line file for the same
/// result.
///
/// [`registry`] calls it. Hosting an integration's server is the registry's
/// job, and this module still never reads a credential — [`registry`] does,
/// through a projection of its own that no response type can reach.
pub mod base_url;
/// What a failed credential check concluded — refused, or never answered (#521).
/// Read by the five validators below and by [`token_validate`], which is the one
/// caller that acts on the difference.
pub mod check;
pub mod confluence;
pub mod github;
pub mod google;
pub mod jira;
pub mod slack;
pub mod telegram;

/// The Start/Stop/Reload lifecycle, and the one place in the port that reads
/// `integrations.credentials` (#311).
///
/// Kept out of this file deliberately. The "Secrets" note below is a rule about
/// *this* module — the column is never selected here and `auth` is a boolean
/// before it leaves SQLite — and it stays literally true with the secrets
/// projection living next door, where nothing that builds a response can see it.
pub mod oauth;
pub mod registry;
/// `POST /api/integrations/{id}/auth/validate` — five remote validations, each
/// writing its own `auth` payload. Beside `registry` for the same reason: it is
/// the second place in the port that reads `integrations.credentials`, and this
/// module's "Secrets" rule stays literally true with it living next door.
pub mod token_validate;
pub mod webhook;

use std::collections::BTreeMap;
use std::path::Path;

use axum::http::Method;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::gotime::GoTime;
use super::writes::{WriteError, decode_body, finish};

/// One integration as `scrubIntegration` renders it.
///
/// **Field order is alphabetical, not logical.** Go builds this as a
/// `map[string]any` and `encoding/json` sorts map keys, so the handler's source
/// order is not the wire order. Declaring the fields already sorted states that
/// once, here, rather than leaving it to a container's iteration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScrubbedIntegration {
    /// Which of the provider's auth methods this row was configured with, so
    /// the editor can reopen on the tab the user chose (#513).
    ///
    /// **A wire addition with no Go ancestor.** `scrubIntegration`'s map had no
    /// such key; this one exists because the alternative — the UI guessing from
    /// `provider.modes[0]` — is what made a bot-token Slack integration
    /// unreachable in the first place. It sorts first, before `authenticated`,
    /// which is where the alphabetical rule above puts it. Empty means "the row
    /// records no mode", which is every row of a single-mode provider.
    ///
    /// **It is a discriminator, never a secret**, and that is enforced rather
    /// than asserted: the value is drawn out of `credentials` *in SQLite* and
    /// only if it is one of [`AUTH_MODES`], so no other byte of that column can
    /// leave the database through this field however a `PUT` filled it. See
    /// [`auth_mode_sql`].
    pub auth_mode: String,
    /// `IsAuthenticated()`: a stored `auth` that is present, non-empty and not
    /// the four bytes `null`. Computed in SQL so the token itself never reaches
    /// this process.
    pub authenticated: bool,
    pub created_at: GoTime,
    pub enabled: bool,
    /// Whether a Slack **app-level** token is stored — never the token (#566).
    ///
    /// The same discipline `has_credentials` states one field below, for the
    /// same reason and by the same means: [`has_app_token_sql`] decides it
    /// inside SQLite, so the `xapp-` bytes never exist in this process to be
    /// echoed. It reads `false` for every row that stores no `app_token` key,
    /// which is every Slack row written before this field existed and every row
    /// of every other provider, none of whose forms writes one. The SQL is
    /// **not** scoped by `type` — no validator rejects an unknown key, so an
    /// API caller can put an `app_token` in a Telegram blob and see this report
    /// `true`. Nothing follows from it: the switch that consults it answers 400
    /// for any type but `slack`.
    ///
    /// Alphabetically `enabled` < `has_app_token` < `has_credentials`, and the
    /// field order **is** the wire order.
    pub has_app_token: bool,
    /// Whether a credential is stored — **not** the credential (#515).
    ///
    /// A wire addition with no Go ancestor, and the only way an edit form can
    /// tell "a secret is stored" from "no secret" now that omitting the field
    /// preserves it: without it the UI cannot know whether leaving the input
    /// alone keeps something or keeps nothing. Computed in SQL by
    /// [`has_credentials_sql`], the same discipline `authenticated` uses, so the
    /// value itself never reaches this process.
    ///
    /// It sits here because the field order **is** the wire order and this one
    /// is alphabetical (Go built the object from a map): `enabled` <
    /// `has_app_token` < `has_credentials` < `id`.
    pub has_credentials: bool,
    pub id: String,
    /// Whether the Slack inbound worker should be running for this row (#566).
    ///
    /// A plain column of migration 39's, not a computed one: the switch
    /// `PUT /api/integrations/{id}/inbound` writes. `false` for every row that
    /// predates it and for every provider that has no inbound half.
    ///
    /// The three `inbound_*` fields sit between `id` and `name` because the
    /// order here is alphabetical, not logical — see this type's own header.
    pub inbound_enabled: bool,
    /// The last failure the inbound worker recorded, or empty (#566).
    ///
    /// Written by the worker (#567), never by the switch: a disable leaves the
    /// last error where it was rather than editing history, and the worker
    /// clears it on its next successful connection.
    pub inbound_error: String,
    /// What the inbound worker is doing, or empty when it has never run (#566).
    ///
    /// Also the worker's to write (#567); this release only reads it back.
    pub inbound_status: String,
    pub name: String,
    /// A nil Go map is `null` and an empty one is `{}`, and the stored column
    /// decides which — so this is an `Option`, and the inner map is a
    /// `BTreeMap` because Go marshals map keys sorted.
    pub services: Option<BTreeMap<String, ServiceConfig>>,
    #[serde(rename = "type")]
    pub integration_type: String,
    pub updated_at: GoTime,
}

/// One enabled service of an integration. Mirrors `config.ServiceConfig`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceConfig {
    #[serde(default, deserialize_with = "super::gojson::null_is_zero_value")]
    pub enabled: bool,
    /// A nil slice is `null` and an empty one is `[]`; the stored value decides.
    /// A `null` **element** is `""`, which is Go's answer too (#295).
    ///
    /// **No `#[serde(default)]`, deliberately.** It carried one until #295 made
    /// it redundant — `Option<GoList<_>>` gets `None` from `missing_field`
    /// without it — and its only remaining effect was the derive's `visit_seq`
    /// arm, which admits an array with as many elements as the struct has
    /// defaulted fields. That is what made `{"services":{"s":[]}}` a 201 where
    /// Go answers 400. See [`super::gojson::GoList`].
    pub tools: Option<super::gojson::GoList<String>>,
}

/// One tool an enabled, authenticated integration exposes. Mirrors
/// `service.AvailableTool`, which is a struct — so this order *is* declaration
/// order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AvailableTool {
    pub integration_id: String,
    pub integration_name: String,
    pub tool_name: String,
    /// `mcp__<integration id>__<tool>`.
    pub qualified_name: String,
    pub service: String,
}

/// One inbound-message rule. Mirrors `config.TriggerRule`.
///
/// The five execution settings after the filters are migration 39's (#563).
/// They sit between `filter_chat_ids` and the timestamps because a Go struct's
/// declaration order **is** its key order on the wire, and every other type here
/// carries `created_at`/`updated_at` last. Each spells "the dispatcher's own
/// default" as the zero value, so a rule written before that migration reads
/// back with all five empty and behaves exactly as it did. The automations
/// pair (#681) follows them for the same reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TriggerRule {
    pub id: String,
    pub integration_id: String,
    pub name: String,
    pub agent_slug: String,
    pub enabled: bool,
    pub filter_prefix: String,
    pub filter_keywords: Option<Vec<String>>,
    pub filter_chat_ids: Option<Vec<String>>,
    /// The Slack users this rule answers (#688), and on Slack empty is nobody.
    /// Stored trimmed and deduplicated, never `null`: a write always stores a
    /// list and migration 53 defaulted the column to `[]`.
    pub filter_user_ids: Option<Vec<String>>,
    pub model: String,
    pub working_directory: String,
    pub settings_profile_id: String,
    pub permission_mode: String,
    /// 0 means the dispatcher's `RUN_TIMEOUT`, not "time out immediately".
    pub timeout_minutes: i64,
    /// The task this rule starts (#681), `""` while it is not linked to one.
    /// No foreign key: a write refuses an id that names no task, and a task
    /// deleted afterwards leaves a dangling id for the reader to handle.
    pub task_id: String,
    /// Whether a reply continues the conversation (#681). Stored and
    /// round-tripped only until #686 reads it; migration 48 turned it on for
    /// every rule that existed, because those already continue.
    pub continue_on_reply: bool,
    pub created_at: GoTime,
    pub updated_at: GoTime,
}

/// The inclusive upper bound on a rule's own run timeout, in minutes.
///
/// Four hours. High enough that no legitimate run is refused, low enough that a
/// mistyped value cannot park a subprocess for a week.
pub(crate) const RULE_MAX_TIMEOUT_MINUTES: i64 = 240;

/// Every `auth_mode` a credential blob may legitimately carry.
///
/// The set `integration_credentials`' validators accept: `pat` for github,
/// `bot_token` and `oauth` for slack. Every other provider is single-mode and
/// writes no `auth_mode` at all.
///
/// `every_declared_auth_mode_is_one_a_validator_accepts` probes those validators
/// and holds this list to them, so a literal here that nothing accepts fails.
/// **It cannot prove the converse** — the accepted set lives in `match` arms
/// with nothing to enumerate — so a mode added to a validator and not to this
/// list is guarded by the notes on `validate_slack` and `validate_github`, where
/// that edit is made. Read the test's own doc before relying on either
/// direction.
const AUTH_MODES: [&str; 3] = ["bot_token", "oauth", "pat"];

/// `auth_mode`, as an expression that cannot return anything but [`AUTH_MODES`]
/// or the empty string.
///
/// **This is the one place the `credentials` column appears in a read, and the
/// allowlist is why it may.** The module header's rule is that a stored secret
/// never exists in this process to be echoed; an unfiltered
/// `json_extract(credentials, '$.auth_mode')` would weaken it to a promise
/// about one key, and `update` validates nothing, so a `PUT` can put any string
/// under that key. Comparing against a fixed set of literals *inside SQLite*
/// keeps the original guarantee exactly: a value this module did not already
/// know cannot cross the boundary.
///
/// The `CASE` is nested rather than `AND`-ed because `json_extract` raises on a
/// column that is not JSON, and `''` is what a `PUT` that omits `credentials`
/// leaves behind (see [`update`]).
fn auth_mode_sql() -> String {
    let allowed = AUTH_MODES
        .iter()
        .map(|m| format!("'{m}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "CASE WHEN json_valid(credentials) THEN
                CASE WHEN json_extract(credentials, '$.auth_mode') IN ({allowed})
                     THEN json_extract(credentials, '$.auth_mode')
                     ELSE '' END
              ELSE '' END"
    )
}

/// `auth_mode_sql`'s answer for a credential blob this process is already
/// holding, for the two writes that build their response by hand instead of
/// re-reading the row.
pub(crate) fn auth_mode_of(credentials: &str) -> String {
    serde_json::from_str::<serde_json::Value>(credentials)
        .ok()
        .as_ref()
        .and_then(|v| v.get("auth_mode"))
        .and_then(|v| v.as_str())
        .filter(|mode| AUTH_MODES.contains(mode))
        .unwrap_or_default()
        .to_string()
}

/// The projection every integration read shares.
///
/// The blob itself is never selected — see this module's header. What is, and
/// only in SQL: `auth` as a boolean (`authenticated`), whether a credential is
/// stored at all (`has_credentials`, #515) and which auth method the row was
/// configured with (`auth_mode`, #513, through [`auth_mode_sql`]'s allowlist).
/// `ORDER BY name ASC` is the store's, and it has no tiebreak in Go either.
///
/// A function rather than a `const` since #515, because it interpolates
/// [`has_credentials_sql`] — which `existing_for_update` needs too, and one
/// predicate written out twice is one that drifts — and since #513
/// [`auth_mode_sql`] as well. Both callers already built their statement with
/// `format!`.
fn integration_columns() -> String {
    format!(
        "SELECT id, name, type, enabled,
            (auth IS NOT NULL AND auth != '' AND auth != 'null') AS authenticated,
            {} AS has_credentials,
            services, created_at, updated_at,
            {} AS auth_mode,
            {} AS has_app_token,
            inbound_enabled, inbound_status, inbound_error
     FROM integrations",
        has_credentials_sql(),
        auth_mode_sql(),
        has_app_token_sql()
    )
}

/// "This row stores a credential", decided in SQL so the blob is never selected.
///
/// Three shapes mean *no* credential and all three are reachable: `''` (what a
/// pre-#515 `PUT` that omitted the key wrote, so every install has rows like
/// this), the literal four bytes `null`, and `{}` — the column's own default,
/// what `create`'s validator calls "credentials are empty", and what an
/// explicit clear now stores.
///
/// Two differences from `authenticated`'s otherwise identical predicate, both
/// deliberate. There is no `IS NOT NULL` arm, because `credentials` is
/// `NOT NULL DEFAULT '{}'` where `auth` is nullable — an unreachable clause
/// reads as a case somebody checked. And `TRIM` is here because `auth` is
/// written by the OAuth flow, which only ever emits compact JSON, while
/// `credentials` is stored **verbatim from the caller**: ` {} ` is a body this
/// endpoint accepts, and untrimmed it would report a credential that is not
/// there.
///
/// The trim covers **exterior** whitespace only, so `{ }` still reads as a
/// credential. That is an approximation and it is the deliberate one: deciding
/// otherwise means parsing the blob, which is reading it, which this module may
/// not do. Nothing the UI sends can reach it — `JSON.stringify` emits no
/// interior space — and `authenticated` still reports the truth beside it.
///
/// The trim set is spelled out rather than left to a bare `TRIM(X)`, which in
/// SQLite removes **spaces only** while Rust's `str::trim` removes every
/// Unicode whitespace character — so the two spellings disagreed on a stored
/// `"\n"`, which is what [`tests::the_two_has_credentials_rules_agree`] caught.
/// Both sides now trim exactly these four ASCII bytes and nothing else.
/// (A function only because a `const` cannot interpolate the trim set, which
/// appears three times.)
fn has_credentials_sql() -> String {
    // Space, tab, LF, CR — the same four `stores_a_credential` trims.
    const WS: &str = "char(32) || char(9) || char(10) || char(13)";
    format!(
        "(TRIM(credentials, {WS}) != ''
             AND TRIM(credentials, {WS}) != 'null'
             AND TRIM(credentials, {WS}) != '{{}}')"
    )
}

/// "This row stores a Slack app-level token", decided in SQL so the token is
/// never selected (#566).
///
/// [`has_credentials_sql`]'s discipline applied to one key rather than to the
/// whole blob, and the reasons are that function's: what leaves SQLite is a
/// boolean, and the trim set is spelled out because SQLite's `TRIM(X, Y)`
/// removes exactly the bytes of `Y` where Rust's `str::trim` removes every
/// Unicode whitespace character — the two spellings have to agree, and
/// [`tests::the_two_has_app_token_rules_agree`] is what holds them to it.
///
/// The `CASE` is nested rather than `AND`-ed for [`auth_mode_sql`]'s reason:
/// `json_extract` raises on a column that is not JSON, and `''` is what a `PUT`
/// omitting `credentials` used to leave behind. `json_type` narrows it further
/// to a **text** value, so a stored `"app_token": 7` reports `false` here and
/// in [`stores_an_app_token`] alike rather than each guessing.
///
/// Note what this is not: it is not an allowlist like [`auth_mode_sql`]'s,
/// because nothing of the value crosses the boundary — only whether there is
/// one.
fn has_app_token_sql() -> String {
    has_token_sql("app_token")
}

/// [`has_app_token_sql`]'s rule for any one credential key (#676): Slack's
/// inbound worker needs `app_token`, Telegram's needs `bot_token`, and the
/// inbound switch asks the same question of each.
///
/// `key` is a constant from [`inbound_token_key`], never request data — it is
/// formatted into the statement.
fn has_token_sql(key: &str) -> String {
    // The same four bytes `has_credentials_sql` trims.
    const WS: &str = "char(32) || char(9) || char(10) || char(13)";
    format!(
        "CASE WHEN json_valid(credentials) THEN
                CASE WHEN json_type(credentials, '$.{key}') = 'text'
                     THEN TRIM(json_extract(credentials, '$.{key}'), {WS}) != ''
                     ELSE 0 END
              ELSE 0 END"
    )
}

/// The credential an integration type's inbound worker cannot run without, or
/// `None` for a type with no inbound transport.
///
/// One table, read by the two writes that must agree: `update_inbound`, which
/// refuses to enable a row that stores none, and `update`, which turns the
/// switch off when a write removes it.
fn inbound_token_key(integration_type: &str) -> Option<&'static str> {
    match integration_type {
        "slack" => Some("app_token"),
        "telegram" => Some("bot_token"),
        _ => None,
    }
}

/// [`has_app_token_sql`] over bytes this process already holds, for the writes
/// that build their response by hand instead of re-reading the row.
///
/// Kept in step with the SQL by [`tests::the_two_has_app_token_rules_agree`],
/// exactly as [`stores_a_credential`] is with [`has_credentials_sql`].
pub(crate) fn stores_an_app_token(raw: &str) -> bool {
    stores_a_token(raw, "app_token")
}

/// [`has_token_sql`] over bytes this process already holds.
fn stores_a_token(raw: &str, key: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .as_ref()
        .and_then(|v| v.get(key))
        .and_then(|v| v.as_str())
        // `str::trim`, deliberately not — see `stores_a_credential`.
        .is_some_and(|token| !token.trim_matches([' ', '\t', '\n', '\r']).is_empty())
}

/// [`has_credentials_sql`] over bytes this process already holds, for the two
/// writes that know what they just stored and must not re-read it.
///
/// Kept in step with the SQL by
/// [`tests::the_two_has_credentials_rules_agree`], which runs both over the
/// same shapes — a second spelling of a rule is a rule that drifts.
fn stores_a_credential(raw: &str) -> bool {
    // `str::trim`, deliberately not: it removes every Unicode whitespace
    // character and SQLite's `TRIM(X, Y)` removes exactly the bytes in `Y`.
    let raw = raw.trim_matches([' ', '\t', '\n', '\r']);
    !raw.is_empty() && raw != "null" && raw != "{}"
}

fn scan_integration(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScrubbedIntegration> {
    let enabled: i64 = row.get(3)?;
    let authenticated: i64 = row.get(4)?;
    let has_credentials: i64 = row.get(5)?;
    let services: String = row.get(6)?;
    let created_at: String = row.get(7)?;
    let updated_at: String = row.get(8)?;
    let has_app_token: i64 = row.get(10)?;
    let inbound_enabled: i64 = row.get(11)?;
    Ok(ScrubbedIntegration {
        // Index 9, appended last: the columns are positional, and `auth_mode`
        // is deliberately not in wire order here — the struct decides that.
        auth_mode: row.get(9)?,
        authenticated: authenticated != 0,
        created_at: super::gotime::from_sql_text(&created_at, 7)?,
        enabled: enabled != 0,
        has_app_token: has_app_token != 0,
        has_credentials: has_credentials != 0,
        id: row.get(0)?,
        inbound_enabled: inbound_enabled != 0,
        inbound_error: row.get(13)?,
        inbound_status: row.get(12)?,
        name: row.get(1)?,
        services: decode_services(&services),
        integration_type: row.get(2)?,
        updated_at: super::gotime::from_sql_text(&updated_at, 8)?,
    })
}

/// `json.Unmarshal` into a `map[string]ServiceConfig`: a stored `null` leaves
/// the map nil, and so does anything unparseable — Go's store would fail the
/// whole request on the latter, but it stores what it wrote and what it wrote
/// is always an object.
fn decode_services(raw: &str) -> Option<BTreeMap<String, ServiceConfig>> {
    if raw.trim().is_empty() {
        return None;
    }
    match serde_json::from_str::<Option<BTreeMap<String, ServiceConfig>>>(raw) {
        Ok(services) => services,
        Err(e) => {
            log::warn!("native integrations: malformed services column: {e}");
            None
        }
    }
}

/// Every integration, ordered by name. `make(..., 0, len)` on the Go side, so
/// an install with none answers `[]` rather than `null`.
pub fn list(db_path: &Path) -> Result<Vec<ScrubbedIntegration>, String> {
    let conn = super::db::open_read_only(db_path)?;
    let sql = format!("{}\n     ORDER BY name ASC", integration_columns());
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("preparing integration list: {e}"))?;
    let rows = stmt
        .query_map([], scan_integration)
        .map_err(|e| format!("listing integrations: {e}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| format!("scanning integration: {e}"))?);
    }
    Ok(out)
}

/// One integration, or `None` when no row has that id.
pub fn get(db_path: &Path, id: &str) -> Result<Option<ScrubbedIntegration>, String> {
    let conn = super::db::open_read_only(db_path)?;
    let sql = format!("{}\n     WHERE id = ?1", integration_columns());
    conn.query_row(&sql, [id], scan_integration)
        .optional()
        .map_err(|e| format!("getting integration {id:?}: {e}"))
}

/// `AvailableTools`: every tool of every **enabled and authenticated**
/// integration's **enabled** services.
///
/// Note what the filter is not: it is the integration's own two flags, not the
/// running MCP server's state, so this is a pure read of the same rows the list
/// serves. An integration that is enabled but unauthenticated contributes
/// nothing, which is why a freshly created one shows no tools.
pub fn available_tools(db_path: &Path) -> Result<Vec<AvailableTool>, String> {
    let mut tools = Vec::new();
    for cfg in list(db_path)? {
        if !cfg.enabled || !cfg.authenticated {
            continue;
        }
        let Some(services) = &cfg.services else {
            continue;
        };
        for (service_name, service) in services {
            if !service.enabled {
                continue;
            }
            for tool_name in service.tools.iter().flat_map(|tools| tools.iter()) {
                tools.push(AvailableTool {
                    integration_id: cfg.id.clone(),
                    integration_name: cfg.name.clone(),
                    tool_name: tool_name.clone(),
                    qualified_name: format!("mcp__{}__{}", cfg.id, tool_name),
                    service: service_name.clone(),
                });
            }
        }
    }
    Ok(tools)
}

/// `ListRules`: one integration's trigger rules, oldest first.
///
/// No existence check on the integration, matching Go: an unknown id is an
/// empty list rather than a 404.
pub fn list_trigger_rules(
    db_path: &Path,
    integration_id: &str,
) -> Result<Vec<TriggerRule>, String> {
    let conn = super::db::open_read_only(db_path)?;
    let mut stmt = conn
        .prepare(&format!(
            "{TRIGGER_RULE_COLUMNS} WHERE integration_id = ?1 ORDER BY created_at ASC"
        ))
        .map_err(|e| format!("preparing trigger rule list: {e}"))?;
    let rows = stmt
        .query_map([integration_id], scan_trigger_rule)
        .map_err(|e| format!("listing trigger rules: {e}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| format!("scanning trigger rule: {e}"))?);
    }
    Ok(out)
}

/// The projection both rule reads share, so the by-id lookup the write path
/// needs cannot drift from the list — and so that `scan_trigger_rule`'s
/// **positional** `row.get(N)` has exactly one column order to be right about.
const TRIGGER_RULE_COLUMNS: &str = "SELECT id, integration_id, name, agent_slug, enabled,
                    filter_prefix, filter_keywords, filter_chat_ids,
                    model, working_directory, settings_profile_id,
                    permission_mode, timeout_minutes,
                    created_at, updated_at,
                    task_id, continue_on_reply, filter_user_ids
             FROM trigger_rules";

fn scan_trigger_rule(row: &rusqlite::Row<'_>) -> rusqlite::Result<TriggerRule> {
    let enabled: i64 = row.get(4)?;
    let keywords: String = row.get(6)?;
    let chat_ids: String = row.get(7)?;
    let created_at: String = row.get(13)?;
    let updated_at: String = row.get(14)?;
    let continue_on_reply: i64 = row.get(16)?;
    let user_ids: String = row.get(17)?;
    Ok(TriggerRule {
        id: row.get(0)?,
        integration_id: row.get(1)?,
        name: row.get(2)?,
        agent_slug: row.get(3)?,
        enabled: enabled != 0,
        filter_prefix: row.get(5)?,
        filter_keywords: super::gojson::decode_string_list(&keywords),
        filter_chat_ids: super::gojson::decode_string_list(&chat_ids),
        filter_user_ids: super::gojson::decode_string_list(&user_ids),
        model: row.get(8)?,
        working_directory: row.get(9)?,
        settings_profile_id: row.get(10)?,
        permission_mode: row.get(11)?,
        timeout_minutes: row.get(12)?,
        task_id: row.get(15)?,
        continue_on_reply: continue_on_reply != 0,
        created_at: super::gotime::from_sql_text(&created_at, 13)?,
        updated_at: super::gotime::from_sql_text(&updated_at, 14)?,
    })
}

/// One rule by its own id, regardless of which integration owns it — the
/// ownership comparison is the caller's, because Go's is what produces the 403.
fn trigger_rule_by_id(
    conn: &rusqlite::Connection,
    rule_id: &str,
) -> rusqlite::Result<Option<TriggerRule>> {
    conn.query_row(
        &format!("{TRIGGER_RULE_COLUMNS} WHERE id = ?1"),
        [rule_id],
        scan_trigger_rule,
    )
    .optional()
}

// ─── OAuth (#318) ─────────────────────────────────────────────────────────────

/// `map[string]bool{"authenticated": …}` — one key, so nothing to sort.
#[derive(Serialize)]
struct AuthStatusResponse {
    authenticated: bool,
}

/// `map[string]string{"auth_url": …}`.
#[derive(Serialize)]
struct AuthStartResponse {
    auth_url: String,
}

/// `handleStartOAuth`.
fn start_oauth(db_path: &Path, id: &str) -> Result<super::Answer, WriteError> {
    let auth_url = oauth::flow::start(db_path, id)?;
    let body = super::gojson::to_vec(&AuthStartResponse { auth_url })
        .map_err(|e| WriteError::Fallback(format!("encoding auth start: {e}")))?;
    Ok(super::Answer::json(body))
}

// ─── The seam ─────────────────────────────────────────────────────────────────

/// The routes here that exist **only** in the desktop build (#566).
///
/// The fourth owner of `parity/desktop_routes.json`, whose assertion is set
/// equality over the union of every owner's const — so this list and that file
/// move together or `the_desktop_only_routes_are_recorded_in_both_directions`
/// fails. Everything else this module claims came from Go and is recorded in
/// `read_routes.json` / `write_routes.json`, which are frozen records of Go's
/// surface and cannot carry a route Go never had.
///
/// `slack::channels::ROUTE` (#641) is recorded here too, though the streaming
/// registry answers it: this module owns the `/api/integrations` prefix.
/// `slack::users::ROUTE` (#689) is the same.
pub const ROUTES: &[(&str, &str)] = &[
    ("PUT", "/api/integrations/{id}/inbound"),
    slack::channels::ROUTE,
    slack::users::ROUTE,
];

/// This module's entry in `native::ENDPOINTS`.
pub const ENDPOINT: super::Endpoint = super::Endpoint {
    name: "integrations",
    claims,
    serve,
};

enum Route<'a> {
    List,
    AvailableTools,
    Get(&'a str),
    Triggers(&'a str),
    /// `{id}/triggers/{rid}` — the rule routes that take a rule id.
    Trigger(&'a str, &'a str),
    /// `{id}/auth/start` — begins an OAuth flow and answers its URL (#318).
    AuthStart(&'a str),
    /// `{id}/auth/status` — polls the in-flight flow, or the stored token.
    AuthStatus(&'a str),
    /// `{id}/auth/validate` — validates stored token credentials against the
    /// provider and writes the type-specific `auth` payload (#318).
    AuthValidate(&'a str),
    /// `{id}/webhook/status` — the stored Telegram webhook state (#319).
    WebhookStatus(&'a str),
    /// `{id}/webhook/register` — POST registers with Telegram, DELETE removes.
    WebhookRegister(&'a str),
    /// `{id}/webhook/regenerate-secret` — rotate and re-register.
    WebhookRegenerate(&'a str),
    /// `{id}/inbound` — the Slack inbound on/off switch (#566).
    Inbound(&'a str),
}

/// Match the reads, plus the write routes that share their paths.
///
/// `available-tools` is checked before the `{id}` arm because it is a single
/// segment in the same position, exactly as chi's own route table orders them.
/// Every other `{id}` sibling — `auth/status`, `webhook/status`, the WhatsApp
/// tree — has a further segment and so cannot be reached here.
fn route_of(path: &str) -> Option<Route<'_>> {
    if path == "/api/integrations" {
        return Some(Route::List);
    }
    let rest = path.strip_prefix("/api/integrations/")?;
    if rest == "available-tools" {
        return Some(Route::AvailableTools);
    }
    if let Some(id) = rest.strip_suffix("/triggers") {
        return segment(id).map(Route::Triggers);
    }
    if let Some(id) = rest.strip_suffix("/auth/start") {
        return segment(id).map(Route::AuthStart);
    }
    if let Some(id) = rest.strip_suffix("/auth/status") {
        return segment(id).map(Route::AuthStatus);
    }
    if let Some(id) = rest.strip_suffix("/auth/validate") {
        return segment(id).map(Route::AuthValidate);
    }
    if let Some(id) = rest.strip_suffix("/webhook/status") {
        return segment(id).map(Route::WebhookStatus);
    }
    if let Some(id) = rest.strip_suffix("/webhook/register") {
        return segment(id).map(Route::WebhookRegister);
    }
    if let Some(id) = rest.strip_suffix("/webhook/regenerate-secret") {
        return segment(id).map(Route::WebhookRegenerate);
    }
    if let Some(id) = rest.strip_suffix("/inbound") {
        return segment(id).map(Route::Inbound);
    }
    if let Some((id, tail)) = rest.split_once("/triggers/") {
        return match (segment(id), segment(tail)) {
            (Some(id), Some(rid)) => Some(Route::Trigger(id, rid)),
            _ => None,
        };
    }
    segment(rest).map(Route::Get)
}

fn segment(value: &str) -> Option<&str> {
    if value.is_empty() || value.contains('/') {
        return None;
    }
    Some(value)
}

/// Which of this module's routes are native, by method.
///
/// **The integration `{id}` writes moved in #311**, and what let them move was
/// not a new implementation but a change of *owner*. `PUT` calls
/// `registry.Reload(id)` and `DELETE` calls `registry.Stop(id)`
/// (`internal/service/integration_service.go`); until the Go half could be
/// switched off, a native write there would have persisted the row and left the
/// sidecar's server running on stale config — on an unauthenticated loopback
/// port, holding a token the user had just revoked. The sidecar now runs with
/// `AGENTO_INTEGRATIONS=off:<the types the shell hosts>` and [`registry`] is the
/// only implementation **for those types**, so both effects are reproduced
/// rather than lost. Note the switch is per type, not per process: a write for
/// a `whatsapp` row is declined rather than applied, because nothing here can
/// start or stop its connection (see [`claims`]'s caller and `writes.rs`). All
/// six of the others are hosted as of #313
/// — `github`, `confluence`, `jira`, `slack`, `telegram`, `google` — and the
/// list to read is `registry::HOSTED_TYPES`, never this comment.
///
/// `POST /api/integrations` needed none of that, because `Create` is a pure row
/// write: it never touches the registry, which was verified against the whole
/// function rather than assumed from its siblings.
///
/// The trigger-rule writes are safe for a different reason again: the dispatcher
/// calls `ListRules` **per inbound message** (`internal/trigger/dispatcher.go`),
/// so there is no cached rule set for a native write to leave stale.
fn claims(method: &Method, path: &str) -> bool {
    match route_of(path) {
        Some(Route::List) => method == Method::GET || method == Method::POST,
        Some(Route::AvailableTools) => method == Method::GET,
        Some(Route::Get(_)) => {
            method == Method::GET || method == Method::PUT || method == Method::DELETE
        }
        Some(Route::Triggers(_)) => method == Method::GET || method == Method::POST,
        Some(Route::Trigger(..)) => method == Method::PUT || method == Method::DELETE,
        Some(Route::AuthStart(_)) => method == Method::POST,
        Some(Route::AuthStatus(_)) => method == Method::GET,
        // #318's remaining half. It calls out to the provider, so
        // `token_validate`'s header states the order the registration routes
        // established: everything fallible before the call, and the one write
        // after it is answered natively because Go answers its failure with the
        // same 400 body as a failed validation.
        Some(Route::AuthValidate(_)) => method == Method::POST,
        // #319. The reason this stayed with Go — "asks Telegram, over the
        // network, with the bot token" — was simply wrong: `GetWebhookStatus`
        // reads three columns off the row and composes a URL from the public
        // URL, and `internal/integrations/telegram` has no status call at all.
        // The network belongs to *registration*, which is a different route.
        Some(Route::WebhookStatus(_)) => method == Method::GET,
        // The three that call Telegram. Every fallible step happens *before*
        // the call — an `Err` after a successful `setWebhook` answers 500 for a
        // registration that landed, inviting a retry that registers it twice
        // under a new secret. See `trigger::registration`.
        Some(Route::WebhookRegister(_)) => method == Method::POST || method == Method::DELETE,
        Some(Route::WebhookRegenerate(_)) => method == Method::POST,
        // #566. A desktop-only route with no Go ancestor, so it is recorded in
        // `parity/desktop_routes.json` through [`ROUTES`] rather than in
        // `write_routes.json`, which is a frozen record of Go's surface.
        Some(Route::Inbound(_)) => method == Method::PUT,
        None => false,
    }
}

fn serve(ctx: &super::Ctx, req: &super::Request) -> Result<super::Answer, String> {
    let db = &ctx.db_path;
    if req.method != Method::GET {
        return match route_of(req.path) {
            Some(Route::List) => finish(create(db, req.body)),
            Some(Route::Get(id)) if req.method == Method::PUT => finish(update(db, id, req.body)),
            Some(Route::Get(id)) if req.method == Method::DELETE => finish(delete(db, id)),
            Some(Route::Triggers(id)) => finish(create_trigger_rule(db, id, req.body)),
            Some(Route::Trigger(id, rid)) if req.method == Method::PUT => {
                finish(update_trigger_rule(db, id, rid, req.body))
            }
            Some(Route::Trigger(id, rid)) => finish(delete_trigger_rule(db, id, rid)),
            Some(Route::AuthStart(id)) => finish(start_oauth(db, id)),
            Some(Route::AuthValidate(id)) => finish(token_validate::serve(db, id)),
            Some(Route::WebhookRegister(id)) if req.method == Method::DELETE => {
                finish(super::trigger::serve_delete(db, id))
            }
            Some(Route::WebhookRegister(id)) => finish(super::trigger::serve_register(db, id)),
            Some(Route::WebhookRegenerate(id)) => finish(super::trigger::serve_regenerate(db, id)),
            Some(Route::Inbound(id)) => finish(update_inbound(db, id, req.body)),
            _ => Err(format!(
                "{} {} is not an integration write",
                req.method, req.path
            )),
        };
    }
    let body = match route_of(req.path) {
        Some(Route::List) => {
            super::gojson::to_vec(&list(db)?).map_err(|e| format!("encoding integrations: {e}"))?
        }

        Some(Route::AvailableTools) => super::gojson::to_vec(&available_tools(db)?)
            .map_err(|e| format!("encoding available tools: {e}"))?,

        // `handleGetIntegration` → `httpErr` → `NotFoundError`'s own wording,
        // answered here since #278.
        Some(Route::Get(id)) => match get(db, id)? {
            Some(cfg) => {
                super::gojson::to_vec(&cfg).map_err(|e| format!("encoding integration: {e}"))?
            }
            None => {
                return super::Answer::error(
                    axum::http::StatusCode::NOT_FOUND,
                    &format!("integration {id:?} not found"),
                );
            }
        },

        Some(Route::Triggers(id)) => super::gojson::to_vec(&list_trigger_rules(db, id)?)
            .map_err(|e| format!("encoding trigger rules: {e}"))?,

        Some(Route::AuthStatus(id)) => {
            let authenticated = match oauth::flow::status(db, id) {
                Ok(authenticated) => authenticated,
                // A read, so the seam wants a `Result<_, String>`; `finish`
                // is the write path's shape. `Internal` and the typed errors
                // carry their own status; `Fallback` becomes a plain 500.
                Err(WriteError::Fallback(reason)) => return Err(reason),
                Err(e) => {
                    let body = super::gojson::to_vec(&super::writes::error_body(&e.message()))
                        .map_err(|enc| format!("encoding error body: {enc}"))?;
                    return Ok(super::Answer::json_status(e.status(), body));
                }
            };
            super::gojson::to_vec(&AuthStatusResponse { authenticated })
                .map_err(|e| format!("encoding auth status: {e}"))?
        }

        Some(Route::WebhookStatus(id)) => super::gojson::to_vec(&webhook::status(db, id)?)
            .map_err(|e| format!("encoding webhook status: {e}"))?,

        // `claims` never admits a GET here — there is no such route, so it
        // falls through to the unrouted 404.
        Some(Route::AuthStart(_))
        | Some(Route::AuthValidate(_))
        | Some(Route::WebhookRegister(_))
        | Some(Route::WebhookRegenerate(_))
        | Some(Route::Trigger(..))
        | Some(Route::Inbound(_))
        | None => return Err(format!("{} is not an integration read", req.path)),
    };
    Ok(super::Answer::json(body))
}

// ─── Writes ───────────────────────────────────────────────────────────────────

/// `CreateIntegrationRequest`.
#[derive(Default, Deserialize)]
#[serde(default)]
struct CreateIntegrationRequest {
    #[serde(deserialize_with = "super::gojson::null_is_zero_value")]
    name: String,
    #[serde(
        rename = "type",
        deserialize_with = "super::gojson::null_is_zero_value"
    )]
    integration_type: String,
    #[serde(deserialize_with = "super::gojson::null_is_zero_value")]
    enabled: bool,
    /// `json.RawMessage`, so a literal `null` is four bytes rather than absent —
    /// which changes which validation error the caller gets. `captured_raw` is
    /// what keeps the two distinguishable.
    #[serde(deserialize_with = "super::gojson::captured_raw")]
    credentials: Option<Box<RawValue>>,
    /// A `null` **value** is the zero `ServiceConfig` to Go, not an error
    /// (#295) — the same rule `Capabilities.mcp` carries, and [`GoStruct`] is
    /// the same third rule (#337): `{"services":{"s":[true,null]}}` filled a
    /// `ServiceConfig` positionally where Go answers 400.
    services: Option<super::gojson::GoMap<super::gojson::GoStruct<ServiceConfig>>>,
}

/// Drop the [`super::gojson::GoStruct`] wrappers a decoded `services` map
/// carries.
///
/// The wrapper is a **decode-time** rule and serializes as its inner value, so
/// the stored bytes and the response bytes are the same either way. Peeling it
/// here is what keeps `ScrubbedIntegration` — a response type — free of a
/// request-side concern.
fn unwrap_services(
    services: super::gojson::GoMap<super::gojson::GoStruct<ServiceConfig>>,
) -> std::collections::BTreeMap<String, ServiceConfig> {
    services
        .0
        .into_iter()
        .map(|(name, service)| (name, service.0))
        .collect()
}

/// `handleCreateIntegration` → `integrationService.Create`.
///
/// Order is load-bearing and is Go's: name, then type, then credentials. A
/// request missing all three reports `name`.
fn create(db_path: &Path, body: &[u8]) -> Result<super::Answer, WriteError> {
    let req = decode_body::<CreateIntegrationRequest>(body)?;

    if req.name.is_empty() {
        return Err(WriteError::validation("name", "name is required"));
    }
    if req.integration_type.is_empty() {
        return Err(WriteError::validation("type", "type is required"));
    }

    let credentials = match super::integration_credentials::validate(
        &req.integration_type,
        req.credentials.as_deref(),
    )? {
        // Jira rewrites what it stores; everyone else stores the caller's bytes.
        Some(normalized) => normalized,
        None => req
            .credentials
            .as_ref()
            .map(|c| c.get().to_string())
            .unwrap_or_default(),
    };

    let id = uuid::Uuid::new_v4().to_string();
    // One timestamp for both columns, as Go takes one `now`.
    let now = super::gotime::now_go_text();
    // `if cfg.Services == nil { cfg.Services = make(...) }` — so an absent
    // `services` is stored and echoed as `{}`, never as `null`.
    let services = unwrap_services(req.services.unwrap_or_default());
    let services_json = super::gojson::to_vec_marshal(&services)
        .map_err(|e| WriteError::Fallback(format!("marshaling services: {e}")))?;
    let services_json = String::from_utf8(services_json)
        .map_err(|e| WriteError::Fallback(format!("services json is not utf-8: {e}")))?;

    let conn = open_for_write(db_path)?;
    conn.execute(
        "INSERT INTO integrations (id, name, type, enabled, credentials, auth, services, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(id) DO UPDATE SET
            name = excluded.name, type = excluded.type, enabled = excluded.enabled,
            credentials = excluded.credentials, auth = excluded.auth,
            services = excluded.services, updated_at = excluded.updated_at",
        rusqlite::params![
            &id,
            &req.name,
            &req.integration_type,
            i64::from(req.enabled),
            &credentials,
            // `authJSON` stays nil on create: nothing is authenticated yet.
            None::<String>,
            &services_json,
            &now,
            &now,
        ],
    )
    .map_err(|e| WriteError::Fallback(format!("saving integration: {e}")))?;

    let created = ScrubbedIntegration {
        // Read off the bytes that were just stored, so the 201 says what the
        // next `GET` will. Jira rewrites its blob, which is why this is taken
        // from `credentials` rather than from the request.
        auth_mode: auth_mode_of(&credentials),
        authenticated: false,
        created_at: parse_written(&now)?,
        enabled: req.enabled,
        // From the bytes just stored rather than a re-read: this is the one
        // path that legitimately holds the blob, because the caller supplied it.
        has_app_token: stores_an_app_token(&credentials),
        has_credentials: stores_a_credential(&credentials),
        id,
        // The three columns' own defaults. A create never enables inbound —
        // that is `PUT /api/integrations/{id}/inbound`, and it refuses a row
        // with no app token, which is a row this one may well be.
        inbound_enabled: false,
        inbound_error: String::new(),
        inbound_status: String::new(),
        name: req.name,
        services: Some(services),
        integration_type: req.integration_type,
        updated_at: parse_written(&now)?,
    };
    // `integrationService.Create`'s own line. `name` is user-authored text the
    // access line does not carry, and that is deliberate — see
    // `writes::service_log_convention`.
    log::info!(
        "integration created id={:?} name={:?}",
        created.id,
        created.name
    );
    encode_created(&created)
}

/// `UpdateIntegrationRequest`.
///
/// Field for field identical to [`CreateIntegrationRequest`] today, and a
/// separate type all the same — Go keeps the two apart "to allow future
/// divergence (e.g. the integration type is immutable after creation)", and
/// collapsing them here would be the port deciding that for it.
#[derive(Default, Deserialize)]
#[serde(default)]
struct UpdateIntegrationRequest {
    #[serde(deserialize_with = "super::gojson::null_is_zero_value")]
    name: String,
    #[serde(
        rename = "type",
        deserialize_with = "super::gojson::null_is_zero_value"
    )]
    integration_type: String,
    #[serde(deserialize_with = "super::gojson::null_is_zero_value")]
    enabled: bool,
    /// Carried as raw bytes from decode to `UPDATE`, never through a
    /// `serde_json::Value` — which would sort keys and respell numbers, and
    /// Go stores this column verbatim. See `writes::decode_body`.
    #[serde(deserialize_with = "super::gojson::captured_raw")]
    credentials: Option<Box<RawValue>>,
    /// Same two rules as the create side's: `null` value is the zero struct
    /// (#295), and an array where a struct belongs is a 400 (#337).
    services: Option<super::gojson::GoMap<super::gojson::GoStruct<ServiceConfig>>>,
}

/// `handleUpdateIntegration` → `integrationService.Update`, then
/// `registry.Reload(id)`.
///
/// **There is no credential validation on this path.**
/// `validateIntegrationCredentials` is called by `Create` and by nothing else,
/// so a `PUT` carrying `{}`, garbage, or no `credentials` key at all is a 200 —
/// as are an empty `name` and an empty `type`. Adding the create-side checks
/// here would refuse requests Go applies.
///
/// **`credentials` used to be overwritten wholesale, and since #515 it is
/// not.** This is the one place the port deliberately diverges from the
/// behaviour it inherited, because that behaviour was data loss: `GET` scrubs
/// the column, so a read-then-write round trip — which is exactly what an edit
/// form is — destroyed the stored secret, and the UI had to demand a re-typed
/// token before it would save a rename. The field is now three-valued, the
/// contract `gateway::config::update_provider` already uses for `api_key`:
///
/// - **absent** — the column is left out of the `SET` list entirely, so the
///   stored blob survives byte for byte. This is what a scrubbed `GET`
///   round-trips to.
/// - **present** — stored verbatim, whatever it is. `{}` and `null` are
///   therefore an explicit *clear*: they replace the secret with a blob that
///   [`stores_a_credential`] reads as empty, which is what `create`'s own
///   validator already calls "credentials are empty". There is no separate
///   sentinel, because "replace with what you sent" needs none.
///
/// The absent arm never reads the stored credential into this process, so the
/// module-header rule holds — it is the same discipline the `auth` rewrite
/// below uses, one level up: *do not read what you only need to keep*.
///
/// Two things the store's upsert does that look like bugs and **are** the
/// behaviour to reproduce:
///
/// - **`services` is not defaulted.** `Create` fills a nil map with `make(...)`
///   before saving; `Update` does not, so an omitted `services` is the literal
///   `null` in the column *and* `null` in the response, where a create would
///   have said `{}`.
/// - **`created_at` is not in the upsert's `DO UPDATE SET` list at all**, which
///   is why nothing here writes it. `cfg.CreatedAt = existing.CreatedAt` exists
///   only to fill the response.
fn update(db_path: &Path, id: &str, body: &[u8]) -> Result<super::Answer, WriteError> {
    let req = decode_body::<UpdateIntegrationRequest>(body)?;

    let conn = open_for_write(db_path)?;
    let Some(existing) = existing_for_update(&conn, id)? else {
        return Err(WriteError::NotFound {
            resource: "integration".to_string(),
            id: id.to_string(),
        });
    };
    decline_a_type_go_still_hosts(id, &existing.integration_type)?;
    // **Before the write, not after.** Its input comes out of the database, so
    // unlike the timestamps this process formats itself it can genuinely fail —
    // and a `Fallback` after `conn.execute` would answer 500 for a `PUT` that
    // already landed, inviting a retry that overwrites the credential and
    // reloads a second time. The reference implementation fails before saving
    // here too. See the invariant in `writes.rs`.
    let created_at = parse_stored(&existing.created_at)?;

    let now = super::gotime::now_go_text();
    // Three-valued, and `.unwrap_or_default()` here was the whole bug: it
    // flattened "the caller sent nothing" into "the caller sent an empty
    // string" and then wrote it.
    let credentials = req.credentials.as_ref().map(|c| c.get());
    // `json.Marshal(cfg.Services)`: a nil map is `null`, an empty one is `{}`.
    let services_json = super::gojson::to_vec_marshal(&req.services)
        .map_err(|e| WriteError::Fallback(format!("marshaling services: {e}")))?;
    let services_json = String::from_utf8(services_json)
        .map_err(|e| WriteError::Fallback(format!("services json is not utf-8: {e}")))?;

    // `auth` is rewritten **in SQL, from itself**, so the token is preserved
    // without ever being read into this process — the rule the whole module is
    // built on, kept on the one write that touches the column.
    //
    // The `CASE` is not decoration. `Save` writes `authJSON`, which is nil
    // unless `cfg.IsAuthenticated()`, and `cfg.Auth` here is `existing.Auth`:
    // the request body has no `auth` field, so `if !cfg.IsAuthenticated()` is
    // *always* true on this path and the branch always preserves. What the
    // round trip does change is the two non-token spellings — a column holding
    // `''` or the literal four bytes `null` fails `IsAuthenticated`, so the
    // update writes SQL `NULL` in its place.
    //
    // Two statements rather than one with a `CASE`, which is
    // `gateway::config::update_provider`'s reasoning verbatim: the difference
    // is *which columns are assigned*, and a
    // `CASE WHEN ?4 IS NULL THEN credentials ELSE ?4 END` would still bind the
    // blob's parameter slot on the path that must not have one.
    // **This write turns the inbound switch off whenever it invalidates it.**
    //
    // `update_inbound` will only *enable* a Slack row that stores an app-level
    // token, on the grounds that the switch would otherwise start a worker that
    // can only fail to connect. Its refusal is worth nothing if the row can
    // arrive in that state from here, and both halves of the condition are
    // reachable through this one write:
    //
    // - **The credential.** #515's contract makes a sent blob replace the
    //   stored one wholly, and the Slack form emits only its mode's fields, so
    //   a routine credential rotation can drop `app_token`. Only the replace
    //   arm: an omitted blob preserves the credential, so it preserves the
    //   switch too.
    // - **The type.** `type` is written straight from the request body and this
    //   write validates nothing, so a row can become `github` with the switch
    //   still on — and there is no way back, because `update_inbound` answers
    //   400 for a type with no inbound transport whichever way the switch is
    //   being moved. A change *between* the two types that have one clears it
    //   as well: the switch was turned on for the other transport, and the
    //   credential it was checked against is not the one the new type needs.
    //
    // The credential is the type's own (#676): `app_token` for Slack,
    // `bot_token` for Telegram — see `inbound_token_key`.
    //
    // Cleared in the same statement, on both arms, rather than left for the
    // worker to discover.
    let clears_inbound = match inbound_token_key(&req.integration_type) {
        None => true,
        Some(key) => {
            existing.integration_type != req.integration_type
                || credentials.is_some_and(|blob| !stores_a_token(blob, key))
        }
    };
    match credentials {
        Some(blob) => conn.execute(
            "UPDATE integrations SET
            name = ?1, type = ?2, enabled = ?3,
            credentials = ?4, services = ?5, updated_at = ?6,
            inbound_enabled = CASE WHEN ?8 THEN 0 ELSE inbound_enabled END,
            auth = CASE
                WHEN auth IS NOT NULL AND auth != '' AND auth != 'null' THEN auth
                ELSE NULL
            END
         WHERE id = ?7",
            rusqlite::params![
                &req.name,
                &req.integration_type,
                i64::from(req.enabled),
                blob,
                &services_json,
                &now,
                id,
                clears_inbound,
            ],
        ),
        None => conn.execute(
            "UPDATE integrations SET
            name = ?1, type = ?2, enabled = ?3,
            services = ?4, updated_at = ?5,
            inbound_enabled = CASE WHEN ?7 THEN 0 ELSE inbound_enabled END,
            auth = CASE
                WHEN auth IS NOT NULL AND auth != '' AND auth != 'null' THEN auth
                ELSE NULL
            END
         WHERE id = ?6",
            rusqlite::params![
                &req.name,
                &req.integration_type,
                i64::from(req.enabled),
                &services_json,
                &now,
                id,
                clears_inbound,
            ],
        ),
    }
    .map_err(|e| WriteError::Fallback(format!("saving integration: {e}")))?;
    drop(conn);

    // **After the write, and its failure is swallowed.** Go logs a reload
    // failure and answers 200 regardless: "row written, server dead" is the
    // accepted outcome. It must never become a `Fallback`: that would report
    // failure for a write that already landed.
    registry::reload_blocking(db_path, id);

    let updated = ScrubbedIntegration {
        // `auth_mode` rides *inside* `credentials`, so it follows the same
        // three-valued rule the column does (#515): the request's blob when one
        // was sent, and the stored mode when the key was absent and the blob
        // therefore survived. Reading it off the request unconditionally would
        // report a mode the row does not have — and the editor reopens on this
        // field, so the next visit would show the wrong tab.
        auth_mode: match credentials {
            Some(blob) => auth_mode_of(blob),
            None => existing.auth_mode,
        },
        authenticated: existing.authenticated,
        created_at,
        enabled: req.enabled,
        // What the row holds *now*: the blob just written when the caller sent
        // one, and whatever was already there when it did not.
        // `app_token` rides inside `credentials`, so it follows the same
        // three-valued rule the column does (#515) — the request's blob when
        // one was sent, the stored answer when the key was absent and the blob
        // therefore survived. A `PUT` that omits `credentials` must not report
        // the app token gone, or the Integrations switch would read as
        // unusable after any unrelated rename.
        has_app_token: match credentials {
            Some(blob) => stores_an_app_token(blob),
            None => existing.has_app_token,
        },
        has_credentials: match credentials {
            Some(blob) => stores_a_credential(blob),
            None => existing.has_credentials,
        },
        id: id.to_string(),
        // `inbound_status` and `inbound_error` are the worker's, so the
        // response reports what the row already holds. `inbound_enabled` is
        // reported the way it was just written — see `clears_inbound` above.
        inbound_enabled: existing.inbound_enabled && !clears_inbound,
        inbound_error: existing.inbound_error,
        inbound_status: existing.inbound_status,
        name: req.name,
        services: req.services.map(unwrap_services),
        integration_type: req.integration_type,
        updated_at: parse_written(&now)?,
    };
    let body = super::gojson::to_vec(&updated)
        .map_err(|e| WriteError::Fallback(format!("encoding integration: {e}")))?;
    log::info!("integration updated id={id:?}");
    Ok(super::Answer::json(body))
}

/// `handleDeleteIntegration` → `integrationService.Delete`.
///
/// The ordering is the reverse of the update's and is Go's: the existence check,
/// then `registry.Stop(id)`, then the row delete. So a delete whose SQL fails
/// leaves the server stopped and the row present — which is exactly what Go
/// does, and is why stopping first is safe to reproduce rather than reorder.
fn delete(db_path: &Path, id: &str) -> Result<super::Answer, WriteError> {
    let conn = open_for_write(db_path)?;
    let Some(integration_type) = integration_type_of(&conn, id)? else {
        return Err(WriteError::NotFound {
            resource: "integration".to_string(),
            id: id.to_string(),
        });
    };
    // Before the `Stop` as well as before the row delete: a type the sidecar
    // hosts has to be stopped by the sidecar, which only happens if Go serves
    // the whole request.
    decline_a_type_go_still_hosts(id, &integration_type)?;

    registry::registry().stop(id);

    conn.execute("DELETE FROM integrations WHERE id = ?1", [id])
        .map_err(|e| WriteError::Fallback(format!("deleting integration: {e}")))?;
    log::info!("integration deleted id={id:?}");
    Ok(super::Answer::no_content())
}

/// `PUT /api/integrations/{id}/inbound` — the inbound on/off switch: Slack's
/// Socket Mode connection (#566) and Telegram's long poll (#676).
///
/// **A route of its own rather than a field on `PUT /api/integrations/{id}`**,
/// and that is the decision worth reading. The integration write is byte-exact
/// against Go and its request body has no ancestor for this; adding one would
/// mean the UI's inbound switch posting the whole record — name, type, services
/// and the three-valued `credentials` contract from #515 — to flip a boolean.
/// One route, one column, one call.
///
/// The order of the three refusals is the write-path rule, not taste: every one
/// of them happens **before** the `UPDATE`, so no answer here describes a row
/// that was half changed.
///
/// - **404** when no row has that id.
/// - **400** for a type with no inbound transport — anything but `slack` and
///   `telegram` ([`inbound_token_key`]).
/// - **422** when enabling a row that does not store the token its worker
///   needs, naming `credentials.app_token` for Slack and
///   `credentials.bot_token` for Telegram — the switch would otherwise turn on
///   a worker that can only fail to connect. Disabling is always allowed, so a
///   row whose credentials were later scrubbed can still be turned off.
///
/// `inbound_status` and `inbound_error` are **not** touched. They are the
/// worker's to write (#567), and a disable that cleared them would erase the
/// reason the user is looking at. Neither is `updated_at`: it tracks the
/// integration record that `PUT /api/integrations/{id}` writes, and the two
/// state columns beside this one will be written by the worker on every
/// reconnection, which must not keep bumping it either.
fn update_inbound(db_path: &Path, id: &str, body: &[u8]) -> Result<super::Answer, WriteError> {
    let req = decode_body::<InboundRequest>(body)?;

    let conn = open_for_write(db_path)?;
    let Some(target) = inbound_target(&conn, id)? else {
        return Err(WriteError::NotFound {
            resource: "integration".to_string(),
            id: id.to_string(),
        });
    };
    let Some(token_key) = inbound_token_key(&target.integration_type) else {
        return Err(WriteError::BadRequest(format!(
            "integration {id:?} is of type {:?}, which has no inbound connection",
            target.integration_type
        )));
    };
    if req.enabled && !target.has_inbound_token {
        return Err(match token_key {
            "app_token" => WriteError::validation(
                "credentials.app_token",
                "an app-level token is required before inbound can be enabled",
            ),
            _ => WriteError::validation(
                "credentials.bot_token",
                "a bot token is required before inbound can be enabled",
            ),
        });
    }

    // Encoded **before** the mutation, per the invariant in `writes.rs`: a
    // `Fallback` after the `UPDATE` would answer 500 for a write that landed.
    let body = super::gojson::to_vec(&InboundState {
        inbound_enabled: req.enabled,
    })
    .map_err(|e| WriteError::Fallback(format!("encoding inbound state: {e}")))?;

    conn.execute(
        "UPDATE integrations SET inbound_enabled = ?1 WHERE id = ?2",
        rusqlite::params![i64::from(req.enabled), id],
    )
    .map_err(|e| WriteError::Fallback(format!("saving inbound state: {e}")))?;
    drop(conn);

    // Nothing below this line may return Fallback.
    //
    // The reload **is** the effect: starting and stopping the inbound worker is
    // the registry's job (#567, #676), so this write ends the way `update` does, and
    // its failure is swallowed for the same reason — the column is already
    // written, and a 500 here would invite a retry of a write that landed.
    registry::reload_blocking(db_path, id);
    log::info!(
        "integration inbound updated id={id:?} enabled={}",
        req.enabled
    );
    Ok(super::Answer::json(body))
}

/// The body of `PUT /api/integrations/{id}/inbound`.
///
/// One key, and `null_is_zero_value` on it like every other defaulted scalar in
/// the port: `{"enabled": null}` and `{}` alike mean `false`, which is what Go
/// decoding into a `bool` does.
#[derive(Default, Deserialize)]
#[serde(default)]
struct InboundRequest {
    #[serde(deserialize_with = "super::gojson::null_is_zero_value")]
    enabled: bool,
}

/// The 200 body: the column as it now stands, under the name the integration
/// read spells it with, so a caller holding a [`ScrubbedIntegration`] can patch
/// the one field rather than re-read the row.
#[derive(Serialize)]
struct InboundState {
    inbound_enabled: bool,
}

/// What [`update_inbound`] needs before it may write, and nothing else.
///
/// `has_inbound_token` is computed by [`has_token_sql`] for the key the row's
/// own type needs, so this stays a read that cannot hold the token — the module
/// header's rule, kept on the one write whose decision depends on a credential.
struct InboundTarget {
    integration_type: String,
    has_inbound_token: bool,
}

fn inbound_target(
    conn: &rusqlite::Connection,
    id: &str,
) -> Result<Option<InboundTarget>, WriteError> {
    conn.query_row(
        &format!(
            "SELECT type,
                    CASE type WHEN 'slack' THEN {}
                              WHEN 'telegram' THEN {}
                              ELSE 0 END AS has_inbound_token
               FROM integrations WHERE id = ?1",
            has_token_sql("app_token"),
            has_token_sql("bot_token")
        ),
        [id],
        |row| {
            let has_inbound_token: i64 = row.get(1)?;
            Ok(InboundTarget {
                integration_type: row.get(0)?,
                has_inbound_token: has_inbound_token != 0,
            })
        },
    )
    .optional()
    .map_err(|e| WriteError::Fallback(format!("looking up integration: {e}")))
}

/// What a `PUT` needs from the row it is replacing, and nothing else.
///
/// `created_at` because the response carries it and the column keeps it;
/// `authenticated` because the response reports it — computed in SQL, so this
/// stays a read that cannot hold a secret; `has_credentials` for the same
/// reason and on the same terms, because a `PUT` that omits the field now
/// preserves the column and so has to report what is *already* there; `type`
/// because it decides whether this process may answer at all. Absent means 404.
struct ExistingIntegration {
    created_at: String,
    authenticated: bool,
    has_credentials: bool,
    /// The same, for the Slack app-level token, and for the same reason: the
    /// blob a `PUT` omits survives, so the response has to report what is
    /// already stored (#566). Computed in SQL, so this read still cannot hold
    /// the token.
    has_app_token: bool,
    /// The three inbound columns, which this write never sets and the response
    /// still carries (#566).
    inbound_enabled: bool,
    inbound_status: String,
    inbound_error: String,
    /// The stored discriminator, for the same reason as `has_credentials`: a
    /// `PUT` that omits `credentials` preserves the column, so the response has
    /// to report what is already there rather than what the request implies.
    auth_mode: String,
    integration_type: String,
}

fn existing_for_update(
    conn: &rusqlite::Connection,
    id: &str,
) -> Result<Option<ExistingIntegration>, WriteError> {
    conn.query_row(
        &format!(
            "SELECT created_at,
                (auth IS NOT NULL AND auth != '' AND auth != 'null') AS authenticated,
                {} AS has_credentials,
                type,
                {} AS auth_mode,
                {} AS has_app_token,
                inbound_enabled, inbound_status, inbound_error
         FROM integrations WHERE id = ?1",
            has_credentials_sql(),
            auth_mode_sql(),
            has_app_token_sql()
        ),
        [id],
        |row| {
            let authenticated: i64 = row.get(1)?;
            let has_credentials: i64 = row.get(2)?;
            let has_app_token: i64 = row.get(5)?;
            let inbound_enabled: i64 = row.get(6)?;
            Ok(ExistingIntegration {
                created_at: row.get(0)?,
                authenticated: authenticated != 0,
                has_credentials: has_credentials != 0,
                has_app_token: has_app_token != 0,
                inbound_enabled: inbound_enabled != 0,
                inbound_status: row.get(7)?,
                inbound_error: row.get(8)?,
                auth_mode: row.get(4)?,
                integration_type: row.get(3)?,
            })
        },
    )
    .optional()
    .map_err(|e| WriteError::Fallback(format!("looking up integration: {e}")))
}

/// Refuse, **before touching the row**, a write whose lifecycle effect belongs
/// to the sidecar.
///
/// `AGENTO_INTEGRATIONS` names the types the shell hosts and Go keeps the rest
/// (#311), so for a slack or whatsapp row it is Go that must fire `Reload` /
/// `Stop` — and Go only does that from its own handler. Serving such a write
/// here would persist the row and leave the sidecar's server on the old
/// credential, which is precisely the stranded-listener bug this issue exists to
/// remove, relocated rather than fixed. WhatsApp is the sharpest case: its
/// "server" is a live whatsmeow connection registered in a package global, so a
/// missed reload strands a socket, not a port.
///
/// A `Fallback` is a 500, which is only honest while nothing has been written
/// yet — which is why both callers check straight after their existence read
/// and before any mutation. The invariant in `writes.rs`.
fn decline_a_type_go_still_hosts(id: &str, integration_type: &str) -> Result<(), WriteError> {
    if registry::hosts_type(integration_type) {
        return Ok(());
    }
    Err(WriteError::Fallback(format!(
        "integration {id:?} is of type {integration_type:?}, whose MCP server the sidecar hosts"
    )))
}

/// `CreateTriggerRuleRequest` / `UpdateTriggerRuleRequest` — identical shapes.
///
/// **The `PUT` is replace, not preserve, and that is deliberate** — the same
/// contract `TaskRequest` states for the five fields #540 restored. A key the
/// caller omits resets its column, because the Integrations form posts the whole
/// rule and none of these fields is a write-only secret that cannot be resent.
/// #515's three-valued `credentials` contract exists *only* because a credential
/// cannot be read back; do not generalise it here.
#[derive(Default, Deserialize)]
#[serde(default)]
struct TriggerRuleRequest {
    #[serde(deserialize_with = "super::gojson::null_is_zero_value")]
    name: String,
    #[serde(deserialize_with = "super::gojson::null_is_zero_value")]
    agent_slug: String,
    #[serde(deserialize_with = "super::gojson::null_is_zero_value")]
    enabled: bool,
    #[serde(deserialize_with = "super::gojson::null_is_zero_value")]
    filter_prefix: String,
    /// A `null` element is `""` to Go, not an error (#295).
    filter_keywords: Option<super::gojson::GoList<String>>,
    filter_chat_ids: Option<super::gojson::GoList<String>>,
    /// The Slack sender allowlist (#688). Replaced like the rest: an omitted
    /// key stores `[]`.
    filter_user_ids: Option<super::gojson::GoList<String>>,
    /// Migration 39's five execution settings (#563).
    #[serde(deserialize_with = "super::gojson::null_is_zero_value")]
    model: String,
    #[serde(deserialize_with = "super::gojson::null_is_zero_value")]
    working_directory: String,
    #[serde(deserialize_with = "super::gojson::null_is_zero_value")]
    settings_profile_id: String,
    #[serde(deserialize_with = "super::gojson::null_is_zero_value")]
    permission_mode: String,
    #[serde(deserialize_with = "super::gojson::null_is_zero_value")]
    timeout_minutes: i64,
    /// The rule→task link and the continuation flag (#681), replaced like
    /// everything else here: an omitted key unlinks the rule and turns the
    /// flag off.
    #[serde(deserialize_with = "super::gojson::null_is_zero_value")]
    task_id: String,
    #[serde(deserialize_with = "super::gojson::null_is_zero_value")]
    continue_on_reply: bool,
}

/// A rule may link only to a task that exists (#681). Empty is "not linked"
/// and is never looked up; the column has no foreign key, so this check at the
/// write is the only thing that keeps a mistyped id out. `update` runs it only
/// for an id that differs from the stored one (#687).
fn check_rule_task(conn: &rusqlite::Connection, task_id: &str) -> Result<(), WriteError> {
    if task_id.is_empty() {
        return Ok(());
    }
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM scheduled_tasks WHERE id = ?1)",
            [task_id],
            |row| row.get(0),
        )
        .map_err(|e| WriteError::Fallback(format!("looking up task {task_id:?}: {e}")))?;
    if !exists {
        return Err(WriteError::validation("task_id", "task not found"));
    }
    Ok(())
}

/// A task an external trigger starts runs read-only unless it says otherwise
/// (#693): linking a rule gives a task with no mode `read_only`, on the rule
/// write's own transaction. Every rule write with a `task_id` asks, changed or
/// not — a task that already has a mode is left alone by
/// [`super::tasks::ensure_mode_for_trigger`].
fn link_task_read_only(conn: &rusqlite::Connection, task_id: &str) -> Result<(), WriteError> {
    if task_id.is_empty() {
        return Ok(());
    }
    super::tasks::ensure_mode_for_trigger(conn, task_id).map_err(WriteError::Fallback)
}

/// The checks `create` and `update` share, after `agent_slug`.
///
/// **An unknown `permission_mode` is refused here, at the write**, so the one
/// who typed it is told. `chat/runner.rs` no longer runs a mode it does not
/// know (#675) and the dispatcher runs such a stored row with prompts denied,
/// but both of those are answers to a row that got past this check, and
/// neither tells anyone which field was wrong. The set is
/// [`chats::CHAT_PERMISSION_MODES`] rather than a list of this module's own.
///
/// `timeout_minutes` is refused rather than clamped for the same reason a bad
/// mode is: a 422 naming the field is the only answer that tells the caller
/// which of the two they got wrong.
///
/// **`bypass` is refused on an unlinked rule (#791).** An unlinked rule has no
/// task, so its own run passes [`crate::native::agent_run::PermissionGate::NotFull`]
/// (#694) and `bypass` is refused on every run. The write refuses the choice
/// up front, naming `permission_mode`, rather than storing a rule whose every
/// run ends in the generic error reply. A linked rule may still carry it: its
/// own permission mode is unused while a task is linked. Existing stored
/// unlinked `bypass` rows are left alone — no migration rewrites them — and
/// read back as stored; any save that leaves that state unchanged is refused.
fn validate_rule_settings(req: &TriggerRuleRequest) -> Result<(), WriteError> {
    if !super::chats::is_valid_permission_mode(&req.permission_mode) {
        return Err(WriteError::validation(
            "permission_mode",
            r#"must be one of "bypass", "default", "plan", "dontAsk", or empty"#,
        ));
    }
    if req.task_id.is_empty() && req.permission_mode == "bypass" {
        return Err(WriteError::validation(
            "permission_mode",
            "bypass requires a linked task: an unlinked rule always runs with permission checks on",
        ));
    }
    if !(0..=RULE_MAX_TIMEOUT_MINUTES).contains(&req.timeout_minutes) {
        return Err(WriteError::validation(
            "timeout_minutes",
            // `tasks.rs`' wording for the same field name under the same
            // bound, minus its "1" -- 0 is this field's "use the default".
            format!("timeout must be between 0 and {RULE_MAX_TIMEOUT_MINUTES} minutes"),
        ));
    }
    Ok(())
}

/// A rule must name the senders it answers: a Telegram rule its chats (#674),
/// a Slack rule its users (#688, [`validate_rule_users`]).
///
/// On Telegram `filter_chat_ids` is the rule's sender allowlist, and the dispatcher reads
/// an empty one as nobody (`match_rule::sender_allowed`), so a rule stored
/// without one could never fire. It is refused here rather than stored, so
/// the write and the filter agree and neither is the only guard. Every entry
/// is a numeric chat id in its canonical spelling, the form the dispatcher
/// compares against (`msg.chat.id.to_string()`): `+42`, `042` and `@name`
/// would be stored and then never match.
///
/// The chat-id check is Telegram's alone. On a Slack rule the same column is a
/// channel selection, and empty there is the workspace-wide default
/// (`select_rule`); a Slack rule's senders are `filter_user_ids`.
fn validate_rule_senders(
    integration_type: &str,
    req: &TriggerRuleRequest,
) -> Result<(), WriteError> {
    if integration_type == "slack" {
        return validate_rule_users(req);
    }
    if integration_type != "telegram" {
        return Ok(());
    }
    let chat_ids = req.filter_chat_ids.as_ref().map(|list| list.0.as_slice());
    let chat_ids = chat_ids.unwrap_or_default();
    if chat_ids.is_empty() {
        return Err(WriteError::validation(
            "filter_chat_ids",
            "at least one chat id is required: a Telegram rule answers only the chats it lists",
        ));
    }
    for chat in chat_ids {
        if chat.parse::<i64>().map(|n| n.to_string()).as_deref() != Ok(chat.as_str()) {
            return Err(WriteError::validation(
                "filter_chat_ids",
                format!("chat id {chat:?} is not a numeric Telegram chat id"),
            ));
        }
    }
    Ok(())
}

/// A rule's `filter_user_ids` as it is stored (#688): each entry trimmed,
/// blanks dropped, duplicates removed keeping the first. An omitted or `null`
/// key is an empty list.
fn rule_user_ids(req: &TriggerRuleRequest) -> Vec<String> {
    let given = req.filter_user_ids.as_ref().map(|list| list.0.as_slice());
    let mut out: Vec<String> = Vec::new();
    for id in given.unwrap_or_default() {
        let id = id.trim();
        if !id.is_empty() && !out.iter().any(|kept| kept == id) {
            out.push(id.to_string());
        }
    }
    out
}

/// Whether `id` is spelled like a Slack user id: `U` or `W`, then one or more
/// uppercase letters or digits.
fn is_slack_user_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    matches!(bytes.next(), Some(b'U' | b'W'))
        && id.len() > 1
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// A Slack rule that is on must name the users it answers (#688).
///
/// `slack::inbound` reads an empty `filter_user_ids` as nobody
/// (`match_rule::sender_allowed`), so an enabled rule stored without one could
/// never fire. It is refused here rather than stored, so the write and the
/// filter agree and neither is the only guard. A rule that is off may be saved
/// with no users: that is how a rule from before migration 53 is edited, and
/// the enabled switch posts the stored rule back, so this same 422 is what
/// keeps it off until a user is listed. An entry that is not spelled like a
/// user id is refused either way, because it would be stored and never match.
fn validate_rule_users(req: &TriggerRuleRequest) -> Result<(), WriteError> {
    let user_ids = rule_user_ids(req);
    if let Some(bad) = user_ids.iter().find(|id| !is_slack_user_id(id)) {
        return Err(WriteError::validation(
            "filter_user_ids",
            format!("user id {bad:?} is not a Slack user id"),
        ));
    }
    if req.enabled && user_ids.is_empty() {
        return Err(WriteError::validation(
            "filter_user_ids",
            "at least one user id is required to enable: a Slack rule answers only the users it lists",
        ));
    }
    Ok(())
}

/// `handleCreateTriggerRule` → `triggerService.CreateRule`.
fn create_trigger_rule(
    db_path: &Path,
    integration_id: &str,
    body: &[u8],
) -> Result<super::Answer, WriteError> {
    let req = decode_body::<TriggerRuleRequest>(body)?;

    // `validateTriggerRule` checks agent_slug first, and integration_id second —
    // the latter can only be empty if the path had an empty segment, which
    // `route_of` already refuses, but the order is kept so the reasoning is
    // visible rather than assumed.
    if req.agent_slug.is_empty() {
        return Err(WriteError::validation(
            "agent_slug",
            "agent_slug is required",
        ));
    }
    validate_rule_settings(&req)?;

    // One transaction, so the rule and the read-only mode it gives its task
    // (#693) land together or not at all.
    let mut conn = open_for_write(db_path)?;
    let conn = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| WriteError::Fallback(format!("begin trigger rule create: {e}")))?;
    let Some(integration_type) = integration_type_of(&conn, integration_id)? else {
        return Err(WriteError::NotFound {
            resource: "integration".to_string(),
            id: integration_id.to_string(),
        });
    };
    validate_rule_senders(&integration_type, &req)?;
    check_rule_task(&conn, &req.task_id)?;

    // One `now` for both columns and for the response: Go takes a single
    // `time.Now()` and writes it to both, so two calls here could store a rule
    // whose `created_at` and `updated_at` differ by a nanosecond.
    let now = super::gotime::now_go_text();
    let stamp = parse_written(&now)?;
    let user_ids = rule_user_ids(&req);
    let rule = TriggerRule {
        id: uuid::Uuid::new_v4().to_string(),
        integration_id: integration_id.to_string(),
        name: req.name,
        agent_slug: req.agent_slug,
        enabled: req.enabled,
        filter_prefix: req.filter_prefix,
        filter_keywords: req.filter_keywords.map(|list| list.0),
        filter_chat_ids: req.filter_chat_ids.map(|list| list.0),
        filter_user_ids: Some(user_ids),
        model: req.model,
        working_directory: req.working_directory,
        settings_profile_id: req.settings_profile_id,
        permission_mode: req.permission_mode,
        timeout_minutes: req.timeout_minutes,
        task_id: req.task_id,
        continue_on_reply: req.continue_on_reply,
        created_at: stamp,
        updated_at: stamp,
    };
    insert_rule(&conn, &rule, &now)?;
    link_task_read_only(&conn, &rule.task_id)?;
    conn.commit()
        .map_err(|e| WriteError::Fallback(format!("commit trigger rule create: {e}")))?;
    log::info!(
        "trigger rule created id={:?} integration_id={:?}",
        rule.id,
        rule.integration_id
    );
    encode_created(&rule)
}

/// `handleUpdateTriggerRule`.
///
/// The ownership check comes **before** the body is decoded, so a malformed
/// payload aimed at another integration's rule is a 403 rather than a 400.
fn update_trigger_rule(
    db_path: &Path,
    integration_id: &str,
    rule_id: &str,
    body: &[u8],
) -> Result<super::Answer, WriteError> {
    // One transaction, for `create_trigger_rule`'s reason.
    let mut conn = open_for_write(db_path)?;
    let conn = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| WriteError::Fallback(format!("begin trigger rule update: {e}")))?;
    let existing = load_rule(&conn, rule_id)?;
    if existing.integration_id != integration_id {
        return Err(WriteError::Forbidden(
            "rule does not belong to this integration".to_string(),
        ));
    }

    let req = decode_body::<TriggerRuleRequest>(body)?;
    if req.agent_slug.is_empty() {
        return Err(WriteError::validation(
            "agent_slug",
            "agent_slug is required",
        ));
    }
    validate_rule_settings(&req)?;
    // The on/off switch posts the stored rule back, so this also refuses
    // turning on a rule that migration 51 turned off, until it lists a chat,
    // and a Slack rule from before migration 53, until it lists a user.
    let integration_type = integration_type_of(&conn, &existing.integration_id)?;
    validate_rule_senders(integration_type.as_deref().unwrap_or_default(), &req)?;
    // Only a *changed* link is looked up (#687). A task deleted after the rule
    // was linked leaves a dangling id here, and the form and the row's enabled
    // switch both send the stored id back: refusing it would make that rule
    // impossible to edit or turn off until it was relinked.
    if req.task_id != existing.task_id {
        check_rule_task(&conn, &req.task_id)?;
    }

    // `UpdateRule` keeps the stored id, integration and creation time and
    // replaces everything else — a field the caller omitted is cleared, not kept.
    let now = super::gotime::now_go_text();
    let user_ids = rule_user_ids(&req);
    let rule = TriggerRule {
        id: existing.id,
        integration_id: existing.integration_id,
        name: req.name,
        agent_slug: req.agent_slug,
        enabled: req.enabled,
        filter_prefix: req.filter_prefix,
        filter_keywords: req.filter_keywords.map(|list| list.0),
        filter_chat_ids: req.filter_chat_ids.map(|list| list.0),
        filter_user_ids: Some(user_ids),
        model: req.model,
        working_directory: req.working_directory,
        settings_profile_id: req.settings_profile_id,
        permission_mode: req.permission_mode,
        timeout_minutes: req.timeout_minutes,
        task_id: req.task_id,
        continue_on_reply: req.continue_on_reply,
        created_at: existing.created_at,
        updated_at: parse_written(&now)?,
    };

    conn.execute(
        "UPDATE trigger_rules SET
            name = ?1, agent_slug = ?2, enabled = ?3,
            filter_prefix = ?4, filter_keywords = ?5, filter_chat_ids = ?6,
            model = ?7, working_directory = ?8, settings_profile_id = ?9,
            permission_mode = ?10, timeout_minutes = ?11,
            updated_at = ?12, task_id = ?13, continue_on_reply = ?14,
            filter_user_ids = ?15
         WHERE id = ?16",
        rusqlite::params![
            &rule.name,
            &rule.agent_slug,
            i64::from(rule.enabled),
            &rule.filter_prefix,
            &marshal_list(&rule.filter_keywords)?,
            &marshal_list(&rule.filter_chat_ids)?,
            &rule.model,
            &rule.working_directory,
            &rule.settings_profile_id,
            &rule.permission_mode,
            rule.timeout_minutes,
            &now,
            &rule.task_id,
            i64::from(rule.continue_on_reply),
            &marshal_list(&rule.filter_user_ids)?,
            &rule.id,
        ],
    )
    .map_err(|e| WriteError::Fallback(format!("updating trigger rule: {e}")))?;
    link_task_read_only(&conn, &rule.task_id)?;

    let body = super::gojson::to_vec(&rule)
        .map_err(|e| WriteError::Fallback(format!("encoding trigger rule: {e}")))?;
    conn.commit()
        .map_err(|e| WriteError::Fallback(format!("commit trigger rule update: {e}")))?;
    log::info!("trigger rule updated id={rule_id:?}");
    Ok(super::Answer::json(body))
}

/// `handleDeleteTriggerRule`. 204, and the same ownership check.
fn delete_trigger_rule(
    db_path: &Path,
    integration_id: &str,
    rule_id: &str,
) -> Result<super::Answer, WriteError> {
    let conn = open_for_write(db_path)?;
    let existing = load_rule(&conn, rule_id)?;
    if existing.integration_id != integration_id {
        return Err(WriteError::Forbidden(
            "rule does not belong to this integration".to_string(),
        ));
    }
    conn.execute("DELETE FROM trigger_rules WHERE id = ?1", [rule_id])
        .map_err(|e| WriteError::Fallback(format!("deleting trigger rule: {e}")))?;
    log::info!("trigger rule deleted id={rule_id:?}");
    Ok(super::Answer::no_content())
}

fn insert_rule(
    conn: &rusqlite::Connection,
    rule: &TriggerRule,
    now: &str,
) -> Result<(), WriteError> {
    conn.execute(
        "INSERT INTO trigger_rules
            (id, integration_id, name, agent_slug, enabled,
             filter_prefix, filter_keywords, filter_chat_ids,
             model, working_directory, settings_profile_id, permission_mode,
             timeout_minutes, created_at, updated_at, task_id, continue_on_reply,
             filter_user_ids)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
        rusqlite::params![
            &rule.id,
            &rule.integration_id,
            &rule.name,
            &rule.agent_slug,
            i64::from(rule.enabled),
            &rule.filter_prefix,
            &marshal_list(&rule.filter_keywords)?,
            &marshal_list(&rule.filter_chat_ids)?,
            &rule.model,
            &rule.working_directory,
            &rule.settings_profile_id,
            &rule.permission_mode,
            rule.timeout_minutes,
            now,
            now,
            &rule.task_id,
            i64::from(rule.continue_on_reply),
            &marshal_list(&rule.filter_user_ids)?,
        ],
    )
    .map_err(|e| WriteError::Fallback(format!("creating trigger rule: {e}")))?;
    Ok(())
}

/// `json.Marshal` of a `[]string`: `null` when nil, `[]` when empty.
fn marshal_list(value: &Option<Vec<String>>) -> Result<String, WriteError> {
    let bytes = super::gojson::to_vec_marshal(value)
        .map_err(|e| WriteError::Fallback(format!("marshaling filter list: {e}")))?;
    String::from_utf8(bytes)
        .map_err(|e| WriteError::Fallback(format!("filter list is not utf-8: {e}")))
}

fn load_rule(conn: &rusqlite::Connection, rule_id: &str) -> Result<TriggerRule, WriteError> {
    trigger_rule_by_id(conn, rule_id)
        .map_err(|e| WriteError::Fallback(format!("looking up trigger rule: {e}")))?
        .ok_or_else(|| WriteError::NotFound {
            resource: "trigger_rule".to_string(),
            id: rule_id.to_string(),
        })
}

/// The type of an existing integration, or `None` for a 404. The `DELETE`'s
/// half of [`existing_for_update`]: it needs the existence check and the type,
/// and nothing else.
fn integration_type_of(
    conn: &rusqlite::Connection,
    id: &str,
) -> Result<Option<String>, WriteError> {
    conn.query_row("SELECT type FROM integrations WHERE id = ?1", [id], |row| {
        row.get::<_, String>(0)
    })
    .optional()
    .map_err(|e| WriteError::Fallback(format!("looking up integration: {e}")))
}

/// Re-read a timestamp this process just formatted.
///
/// The stored text is the source of truth for both the column and the response,
/// so parsing it back is what keeps them identical rather than merely equal.
fn parse_written(text: &str) -> Result<GoTime, WriteError> {
    GoTime::parse_go_string(text)
        .map_err(|e| WriteError::Fallback(format!("re-reading written timestamp: {e}")))
}

/// A timestamp this process is reading back rather than writing — the
/// `created_at` a `PUT` preserves. Same parse as [`parse_written`], different
/// thing to say when it fails.
fn parse_stored(text: &str) -> Result<GoTime, WriteError> {
    GoTime::parse_go_string(text)
        .map_err(|e| WriteError::Fallback(format!("reading stored timestamp: {e}")))
}

fn open_for_write(db_path: &Path) -> Result<rusqlite::Connection, WriteError> {
    let conn = super::db::open_read_write(db_path).map_err(WriteError::Fallback)?;
    super::migrate::verify(&conn).map_err(WriteError::Fallback)?;
    Ok(conn)
}

fn encode_created<T: Serialize>(value: &T) -> Result<super::Answer, WriteError> {
    let body = super::gojson::to_vec(value)
        .map_err(|e| WriteError::Fallback(format!("encoding created row: {e}")))?;
    Ok(super::Answer::json_status(
        axum::http::StatusCode::CREATED,
        body,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    const SCHEMA: &str = "
        CREATE TABLE integrations (
            id          TEXT PRIMARY KEY,
            name        TEXT NOT NULL,
            type        TEXT NOT NULL,
            enabled     INTEGER NOT NULL DEFAULT 0,
            credentials TEXT NOT NULL DEFAULT '{}',
            auth        TEXT,
            services    TEXT NOT NULL DEFAULT '{}',
            created_at  DATETIME NOT NULL,
            updated_at  DATETIME NOT NULL,
            inbound_enabled INTEGER NOT NULL DEFAULT 0,
            inbound_status  TEXT NOT NULL DEFAULT '',
            inbound_error   TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE trigger_rules (
            id                  TEXT PRIMARY KEY,
            integration_id      TEXT NOT NULL,
            name                TEXT NOT NULL DEFAULT '',
            agent_slug          TEXT NOT NULL,
            enabled             INTEGER NOT NULL DEFAULT 1,
            filter_prefix       TEXT NOT NULL DEFAULT '',
            filter_keywords     TEXT NOT NULL DEFAULT '[]',
            filter_chat_ids     TEXT NOT NULL DEFAULT '[]',
            model               TEXT NOT NULL DEFAULT '',
            working_directory   TEXT NOT NULL DEFAULT '',
            settings_profile_id TEXT NOT NULL DEFAULT '',
            permission_mode     TEXT NOT NULL DEFAULT '',
            timeout_minutes     INTEGER NOT NULL DEFAULT 0,
            created_at          DATETIME NOT NULL,
            updated_at          DATETIME NOT NULL,
            task_id             TEXT NOT NULL DEFAULT '',
            continue_on_reply   INTEGER NOT NULL DEFAULT 0,
            filter_user_ids     TEXT NOT NULL DEFAULT '[]'
        );";

    /// The secret is a distinctive string so a leak is unmistakable in any
    /// assertion below.
    const SECRET: &str = "SUPER-SECRET-REFRESH-TOKEN";

    fn fixture() -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().expect("temp file");
        let conn = Connection::open(file.path()).expect("open");
        conn.execute_batch(SCHEMA).expect("schema");
        conn.execute_batch(&format!(
            r#"
            INSERT INTO integrations (id, name, type, enabled, credentials, auth, services,
                                      created_at, updated_at)
            VALUES
              ('zulu-int', 'Zulu <work>', 'telegram', 1,
               '{{"bot_token":"{SECRET}"}}', '{{"access_token":"{SECRET}"}}',
               '{{"messaging":{{"enabled":true,"tools":["send_message","read_chat"]}}}}',
               '2026-08-01 10:00:00 +0000 UTC', '2026-08-02 11:00:00 +0000 UTC'),
              -- Authenticated but disabled: no tools.
              ('alpha-int', 'Alpha', 'google', 0,
               '{{"client_secret":"{SECRET}"}}', '{{"refresh_token":"{SECRET}"}}',
               '{{"gmail":{{"enabled":true,"tools":["send_email"]}}}}',
               '2026-08-01 09:00:00 +0000 UTC', '2026-08-01 09:00:00 +0000 UTC'),
              -- Enabled but never authenticated: no tools either.
              ('mike-int', 'Mike', 'github', 1,
               '{{"pat":"{SECRET}"}}', NULL,
               '{{"repos":{{"enabled":true,"tools":["list_repos"]}}}}',
               '2026-08-01 08:00:00 +0000 UTC', '2026-08-01 08:00:00 +0000 UTC'),
              -- The literal four bytes `null` are NOT authentication. Its
              -- credentials carry a real `auth_mode` beside the secret, which
              -- is what makes the extraction assertions non-vacuous.
              ('november-int', 'November', 'slack', 1,
               '{{"auth_mode":"bot_token","bot_token":"{SECRET}"}}', 'null',
               '{{"chat":{{"enabled":true,"tools":["post"]}}}}',
               '2026-08-01 07:00:00 +0000 UTC', '2026-08-01 07:00:00 +0000 UTC');

            INSERT INTO trigger_rules (id, integration_id, name, agent_slug, enabled,
                                       filter_prefix, filter_keywords, filter_chat_ids,
                                       created_at, updated_at)
            VALUES
              ('r2', 'zulu-int', 'second', 'agent-b', 0, '/go', '["b"]', '[]',
               '2026-08-02 10:00:00 +0000 UTC', '2026-08-02 10:00:00 +0000 UTC'),
              ('r1', 'zulu-int', 'first', 'agent-a', 1, '', '["a","b"]', '["123"]',
               '2026-08-01 10:00:00 +0000 UTC', '2026-08-01 10:00:00 +0000 UTC'),
              ('r3', 'alpha-int', 'other', 'agent-c', 1, '', '[]', '[]',
               '2026-08-01 10:00:00 +0000 UTC', '2026-08-01 10:00:00 +0000 UTC');
            "#
        ))
        .expect("rows");
        file
    }

    /// The trap this endpoint exists around: neither secret column may appear
    /// anywhere in any response, in any shape.
    #[test]
    fn no_response_carries_a_credential_or_a_token() {
        let file = fixture();
        let bodies = [
            super::super::gojson::to_vec(&list(file.path()).expect("list")).expect("encode"),
            super::super::gojson::to_vec(&get(file.path(), "zulu-int").expect("get"))
                .expect("encode"),
            super::super::gojson::to_vec(&available_tools(file.path()).expect("tools"))
                .expect("encode"),
            super::super::gojson::to_vec(
                &list_trigger_rules(file.path(), "zulu-int").expect("rules"),
            )
            .expect("encode"),
        ];
        for body in bodies {
            let json = String::from_utf8(body).expect("utf8");
            assert!(!json.contains(SECRET), "a secret reached the wire: {json}");
            // The **key**, quoted on both sides: since #515 every body carries
            // `has_credentials`, which is a boolean about the column and
            // contains the word. A bare substring check would either fail on
            // that or, softened to a word, stop catching `"credentials":`.
            assert!(!json.contains(r#""credentials""#), "{json}");
            assert!(!json.contains(r#""auth""#), "{json}");
            // The *key*, with its colon, rather than the bare word: since #513
            // `bot_token` is also a legal `auth_mode` value, so a bare-substring
            // check would fail on a discriminator the wire is meant to carry
            // while still passing for `{"bot_token":"…"}` — the shape that
            // would mean the blob itself had been echoed. That form is what is
            // asserted absent.
            assert!(!json.contains(r#""bot_token":"#), "{json}");
        }
    }

    /// The discriminator the editor reopens on (#513): the recorded
    /// `auth_mode`, and `""` for the single-mode providers that record none.
    #[test]
    fn the_recorded_auth_mode_is_read_back() {
        let file = fixture();
        let by_id: BTreeMap<String, String> = list(file.path())
            .expect("list")
            .into_iter()
            .map(|i| (i.id, i.auth_mode))
            .collect();
        // The slack row records one.
        assert_eq!(by_id["november-int"], "bot_token");
        // The other three store a credential blob with no `auth_mode` key.
        assert_eq!(by_id["zulu-int"], "");
        assert_eq!(by_id["alpha-int"], "");
        assert_eq!(by_id["mike-int"], "");
        // `get` reads through the same projection.
        assert_eq!(
            get(file.path(), "november-int")
                .expect("get")
                .unwrap()
                .auth_mode,
            "bot_token"
        );
    }

    /// **The allowlist is the whole reason this read may touch `credentials`.**
    ///
    /// `update` validates nothing, so a `PUT` can store any string under
    /// `auth_mode` — including the token the user meant to put elsewhere. Only
    /// a value SQLite recognised may leave, so an unrecognised one reads as
    /// `""` and never reaches the wire. Reverting `auth_mode_sql` to a bare
    /// `json_extract` fails this.
    ///
    /// The unparseable and empty blobs are here for a different reason:
    /// `json_extract` *raises* on a column that is not JSON, and `''` is what a
    /// `PUT` omitting `credentials` leaves behind — so without the `json_valid`
    /// guard this is not a wrong answer but a failed read of the whole list.
    #[test]
    fn only_a_recognised_auth_mode_leaves_the_credentials_column() {
        let file = tempfile::NamedTempFile::new().expect("temp file");
        let conn = Connection::open(file.path()).expect("open");
        conn.execute_batch(SCHEMA).expect("schema");
        conn.execute_batch(&format!(
            r#"
            INSERT INTO integrations (id, name, type, enabled, credentials, auth, services,
                                      created_at, updated_at)
            VALUES
              ('a', 'A', 'slack', 1, '{{"auth_mode":"{SECRET}"}}', NULL, '{{}}',
               '2026-08-01 10:00:00 +0000 UTC', '2026-08-01 10:00:00 +0000 UTC'),
              ('b', 'B', 'slack', 1, 'not json at all', NULL, '{{}}',
               '2026-08-01 10:00:00 +0000 UTC', '2026-08-01 10:00:00 +0000 UTC'),
              ('c', 'C', 'slack', 1, '', NULL, '{{}}',
               '2026-08-01 10:00:00 +0000 UTC', '2026-08-01 10:00:00 +0000 UTC'),
              -- Not a string: `json_extract` answers a number, which a bare
              -- `row.get::<String>` would fail to convert.
              ('d', 'D', 'slack', 1, '{{"auth_mode":7}}', NULL, '{{}}',
               '2026-08-01 10:00:00 +0000 UTC', '2026-08-01 10:00:00 +0000 UTC'),
              ('e', 'E', 'slack', 1, '{{"auth_mode":"oauth"}}', NULL, '{{}}',
               '2026-08-01 10:00:00 +0000 UTC', '2026-08-01 10:00:00 +0000 UTC');
            "#
        ))
        .expect("rows");

        let rows = list(file.path()).expect("list");
        let modes: Vec<&str> = rows.iter().map(|i| i.auth_mode.as_str()).collect();
        assert_eq!(modes, ["", "", "", "", "oauth"]);

        let body =
            String::from_utf8(super::super::gojson::to_vec(&rows).expect("encode")).expect("utf8");
        assert!(!body.contains(SECRET), "a secret reached the wire: {body}");
    }

    /// Every literal in [`AUTH_MODES`] is one a validator really accepts, and
    /// the empty string is not.
    ///
    /// **Read what this does and does not prove.** It probes
    /// `integration_credentials::validate`, so a literal here that no validator
    /// accepts — a typo, or a mode deleted upstream — fails: the allowlist
    /// cannot rot into permitting a string nothing else recognises. The
    /// *converse* is not provable this way, because the accepted set lives in
    /// `match` arms with no enumeration to read: a mode added to a validator and
    /// not to `AUTH_MODES` is caught only if the sample below happens to name
    /// it. That direction is guarded where the edit is made instead — see the
    /// pointer on `validate_slack` and `validate_github`. The consequence of
    /// missing it is #513's own defect for the new mode (the editor reopens on
    /// the wrong tab), not a leak: an unrecognised value still reads as `""`.
    #[test]
    fn every_declared_auth_mode_is_one_a_validator_accepts() {
        // Every credential field the two multi-mode providers know, so a mode is
        // refused for being unrecognised rather than for a field its own arm
        // happens to require.
        let accepts = |mode: &str| {
            ["slack", "github"].into_iter().any(|integration_type| {
                let blob = format!(
                    r#"{{"auth_mode":"{mode}","bot_token":"t","client_id":"c",
                         "client_secret":"s","personal_access_token":"t"}}"#
                );
                let raw = serde_json::from_str::<Box<RawValue>>(&blob).expect("raw");
                super::super::integration_credentials::validate(
                    integration_type,
                    Some(raw.as_ref()),
                )
                .is_ok()
            })
        };

        for mode in AUTH_MODES {
            assert!(accepts(mode), "{mode:?} is declared but accepted by nobody");
        }
        // `""` is what a row with no recorded mode reads as, so it must never
        // become a declared one — and no validator may start accepting it.
        assert!(!AUTH_MODES.contains(&""));
        assert!(!accepts(""), "an absent auth_mode must not validate");
        // A sample of plausible near-misses, so the literals are not arbitrary.
        for mode in ["app_token", "basic", "user_token", "BOT_TOKEN"] {
            assert!(!accepts(mode), "{mode:?} validates but is not declared");
        }
    }

    /// The same guarantee over the **write** bodies, which the read-side test
    /// above cannot reach: `create` is the one path that legitimately holds the
    /// blob, and `update` echoes a row whose credential it just preserved
    /// without reading. Over the bytes, not over a struct field — a
    /// field-level check only proves the fields the test already knows about.
    #[test]
    fn no_write_response_carries_a_credential_either() {
        let file = migrated();
        let created = create(
            file.path(),
            format!(
                r#"{{"name":"N","type":"github",
                     "credentials":{{"auth_mode":"pat","personal_access_token":"{SECRET}"}}}}"#
            )
            .as_bytes(),
        )
        .expect("create");
        let id = serde_json::from_str::<serde_json::Value>(&body_of(&created)).expect("json")["id"]
            .as_str()
            .expect("an id")
            .to_string();

        let bodies = [
            body_of(&created),
            // The preserve arm…
            body_of(&update(file.path(), &id, br#"{"name":"R","type":"github"}"#).expect("update")),
            // …and the replace arm.
            body_of(
                &update(
                    file.path(),
                    &id,
                    format!(r#"{{"name":"R","type":"github","credentials":{{"pat":"{SECRET}"}}}}"#)
                        .as_bytes(),
                )
                .expect("update"),
            ),
        ];
        for json in bodies {
            assert!(!json.contains(SECRET), "a secret reached the wire: {json}");
            assert!(!json.contains(r#""credentials""#), "{json}");
            // The *key*, with its colon, rather than the bare word — the same
            // narrowing `no_response_carries_a_credential_or_a_token` needed for
            // `bot_token`. Since #513 `pat` is also github's `auth_mode` value,
            // so every one of these bodies legitimately carries `"pat"` as a
            // discriminator; only `"pat":` means the blob itself was echoed.
            assert!(!json.contains(r#""pat":"#), "{json}");
        }
    }

    /// `IsAuthenticated` is "present, non-empty, and not the four bytes
    /// `null`". A stored `'null'` is the case a truthiness check gets wrong.
    #[test]
    fn authentication_is_a_stored_token_that_is_not_the_literal_null() {
        let file = fixture();
        let by_id: BTreeMap<String, bool> = list(file.path())
            .expect("list")
            .into_iter()
            .map(|i| (i.id, i.authenticated))
            .collect();
        assert!(by_id["zulu-int"]);
        assert!(by_id["alpha-int"], "disabled but still authenticated");
        assert!(!by_id["mike-int"], "a NULL column is not authentication");
        assert!(
            !by_id["november-int"],
            "the literal string `null` is not authentication"
        );
    }

    #[test]
    fn integrations_are_ordered_by_name() {
        let file = fixture();
        assert_eq!(
            list(file.path())
                .expect("list")
                .iter()
                .map(|i| i.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Alpha", "Mike", "November", "Zulu <work>"]
        );
    }

    /// Both flags gate a tool, and the qualified name is built from the
    /// integration **id**, not its name.
    #[test]
    fn only_enabled_and_authenticated_integrations_expose_tools() {
        let file = fixture();
        let tools = available_tools(file.path()).expect("tools");
        assert_eq!(
            tools
                .iter()
                .map(|t| t.qualified_name.as_str())
                .collect::<Vec<_>>(),
            vec!["mcp__zulu-int__send_message", "mcp__zulu-int__read_chat"],
            "only the enabled AND authenticated integration contributes"
        );
        assert_eq!(tools[0].integration_name, "Zulu <work>");
        assert_eq!(tools[0].service, "messaging");
        assert_eq!(tools[0].tool_name, "send_message");
    }

    /// A disabled *service* of an otherwise live integration contributes
    /// nothing either.
    #[test]
    fn a_disabled_service_contributes_no_tools() {
        let file = fixture();
        let conn = Connection::open(file.path()).expect("open");
        conn.execute(
            "UPDATE integrations SET services = ?1 WHERE id = 'zulu-int'",
            [r#"{"messaging":{"enabled":false,"tools":["send_message"]}}"#],
        )
        .expect("update");
        assert!(available_tools(file.path()).expect("tools").is_empty());
    }

    #[test]
    fn trigger_rules_are_oldest_first_and_scoped_to_one_integration() {
        let file = fixture();
        let rules = list_trigger_rules(file.path(), "zulu-int").expect("rules");
        assert_eq!(
            rules.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["r1", "r2"]
        );
        assert_eq!(rules[0].filter_keywords, Some(vec!["a".into(), "b".into()]));
        assert_eq!(rules[0].filter_chat_ids, Some(vec!["123".into()]));
        assert!(rules[0].enabled);
        assert!(!rules[1].enabled);
        assert_eq!(rules[1].filter_prefix, "/go");

        // An unknown integration is an empty list, not a failure.
        assert!(
            list_trigger_rules(file.path(), "nope")
                .expect("rules")
                .is_empty()
        );
    }

    /// Key order is alphabetical because Go builds the body from a map, and the
    /// `<` is escaped because `writeJSON` uses `json.Encoder`.
    #[test]
    fn the_integration_shape_is_the_map_go_marshals() {
        let file = fixture();
        let body = super::super::gojson::to_vec(&get(file.path(), "zulu-int").expect("get"))
            .expect("encode");
        assert_eq!(
            String::from_utf8(body).expect("utf8"),
            concat!(
                // #513's addition sorts **first** — `_` is 0x5F and `e` is
                // 0x65, so `auth_mode` precedes `authenticated` — and telegram
                // is single-mode, so it is empty.
                r#"{"auth_mode":"","authenticated":true,"#,
                r#""created_at":"2026-08-01T10:00:00Z","enabled":true,"#,
                // #515's and #566's additions, and their **position** is the
                // assertion: `enabled` < `has_app_token` < `has_credentials` <
                // `id`, which is where the fields sit in the struct. Declared
                // anywhere else they would move a byte on a response whose key
                // order is the contract. This row is telegram, which stores no
                // app-level token and never will.
                r#""has_app_token":false,"has_credentials":true,"#,
                // `<` and `>` arrive escaped: `writeJSON` uses `json.Encoder`,
                // which HTML-escapes by default.
                r#""id":"zulu-int","#,
                // #566's three plain columns, between `id` and `name` for the
                // same alphabetical reason, and empty on every row written
                // before the switch existed.
                r#""inbound_enabled":false,"inbound_error":"","inbound_status":"","#,
                r#""name":"Zulu \u003cwork\u003e","services":{"messaging":"#,
                r#"{"enabled":true,"tools":["send_message","read_chat"]}},"type":"telegram","#,
                r#""updated_at":"2026-08-02T11:00:00Z"}"#,
                "\n"
            )
        );
    }

    /// An install with no integrations answers `[]`, because the Go slice is
    /// preallocated with `make`.
    #[test]
    fn empty_collections_are_arrays_not_null() {
        let file = tempfile::NamedTempFile::new().expect("temp file");
        let conn = Connection::open(file.path()).expect("open");
        conn.execute_batch(SCHEMA).expect("schema");

        for body in [
            super::super::gojson::to_vec(&list(file.path()).expect("list")).expect("encode"),
            super::super::gojson::to_vec(&available_tools(file.path()).expect("tools"))
                .expect("encode"),
            super::super::gojson::to_vec(&list_trigger_rules(file.path(), "x").expect("rules"))
                .expect("encode"),
        ] {
            assert_eq!(String::from_utf8(body).expect("utf8"), "[]\n");
        }
    }

    /// A stored `null` services column is `null` on the wire; a stored `{}` is
    /// `{}`. The store writes both.
    #[test]
    fn a_nil_services_map_is_null_and_an_empty_one_is_an_object() {
        assert_eq!(decode_services("null"), None);
        assert_eq!(decode_services(""), None);
        assert_eq!(decode_services("{}"), Some(BTreeMap::new()));
    }

    #[test]
    fn a_missing_integration_is_none_not_an_error() {
        let file = fixture();
        assert!(get(file.path(), "nope").expect("get").is_none());
    }

    /// A row of a type the desktop app has dropped is still ordinary data.
    ///
    /// **A guard, not a proof of #273.** It passes unchanged on the commit
    /// before it: #273 removed WhatsApp from the *UI*, and the readers here
    /// never looked at `type` to begin with. It exists because the tempting
    /// follow-up is to "finish the job" by filtering the type out at this
    /// layer, and both halves of that would be wrong — the list would lose a
    /// row the user really has, and `available-tools` would stop matching Go,
    /// whose handler never looks at `type` either, on an endpoint whose bar is
    /// byte-identical JSON.
    ///
    /// Its own fixture, so the shared one's byte assertions stay put.
    #[test]
    fn a_dropped_integration_type_is_listed_like_any_other() {
        let file = tempfile::NamedTempFile::new().expect("temp file");
        let conn = Connection::open(file.path()).expect("open");
        conn.execute_batch(SCHEMA).expect("schema");
        conn.execute_batch(
            r#"
            INSERT INTO integrations (id, name, type, enabled, credentials, auth, services,
                                      created_at, updated_at)
            VALUES
              ('wa-int', 'Paired phone', 'whatsapp', 1,
               '{}', '{"device_id":"abc"}',
               '{"messaging":{"enabled":true,"tools":["send_message","send_media"]}}',
               '2026-08-01 10:00:00 +0000 UTC', '2026-08-02 11:00:00 +0000 UTC');
            "#,
        )
        .expect("seed");
        drop(conn);

        let listed = list(file.path()).expect("list");
        assert_eq!(listed.len(), 1, "a whatsapp row must not be filtered out");
        assert_eq!(listed[0].integration_type, "whatsapp");
        assert!(listed[0].authenticated);

        assert!(get(file.path(), "wa-int").expect("get").is_some());

        // Its tools still reach the allowlist picker, exactly as Go reports
        // them. While the sidecar is bundled they still resolve; they stop
        // when it goes. Either way, not something this reader may paper over.
        let tools = available_tools(file.path()).expect("tools");
        let names: Vec<&str> = tools.iter().map(|t| t.tool_name.as_str()).collect();
        assert_eq!(names, ["send_message", "send_media"]);
    }

    #[test]
    fn the_reads_and_the_portable_writes_are_claimed_and_nothing_else_is() {
        assert!(claims(&Method::GET, "/api/integrations"));
        assert!(claims(&Method::GET, "/api/integrations/available-tools"));
        assert!(claims(&Method::GET, "/api/integrations/abc"));
        assert!(claims(&Method::GET, "/api/integrations/abc/triggers"));

        // The writes that moved (#277).
        assert!(claims(&Method::POST, "/api/integrations"));
        assert!(claims(&Method::POST, "/api/integrations/abc/triggers"));
        assert!(claims(&Method::PUT, "/api/integrations/abc/triggers/r1"));
        assert!(claims(&Method::DELETE, "/api/integrations/abc/triggers/r1"));

        // …and the two that moved in #311, once the sidecar stopped hosting
        // the servers they reload and stop.
        assert!(claims(&Method::PUT, "/api/integrations/abc"));
        assert!(claims(&Method::DELETE, "/api/integrations/abc"));
        // Still only those three methods on that path; a PATCH is unrouted.
        assert!(!claims(&Method::PATCH, "/api/integrations/abc"));
        assert!(!claims(&Method::POST, "/api/integrations/abc"));
        // The collection has no PUT/DELETE.
        assert!(!claims(&Method::PUT, "/api/integrations"));
        assert!(!claims(&Method::DELETE, "/api/integrations"));
        // `available-tools` sits in the `{id}` position and must not be
        // swallowed by it — a DELETE there would otherwise try to delete an
        // integration whose id is `available-tools`.
        assert!(!claims(
            &Method::DELETE,
            "/api/integrations/available-tools"
        ));
        assert!(!claims(&Method::PUT, "/api/integrations/available-tools"));

        // A rule id is one segment, and the collection has no PUT/DELETE.
        assert!(!claims(&Method::PUT, "/api/integrations/abc/triggers"));
        assert!(!claims(&Method::POST, "/api/integrations/abc/triggers/r1"));
        assert!(!claims(&Method::PUT, "/api/integrations/abc/triggers/r1/x"));

        // #318: the whole auth surface is the shell's — the OAuth flow, and
        // since this issue's second half the token validation too.
        assert!(claims(&Method::GET, "/api/integrations/abc/auth/status"));
        // #566's switch: PUT and nothing else.
        assert!(claims(&Method::PUT, "/api/integrations/abc/inbound"));
        assert!(!claims(&Method::GET, "/api/integrations/abc/inbound"));
        assert!(!claims(&Method::POST, "/api/integrations/abc/inbound"));
        assert!(!claims(&Method::DELETE, "/api/integrations/abc/inbound"));
        assert!(!claims(&Method::PUT, "/api/integrations//inbound"));
        assert!(!claims(&Method::PUT, "/api/integrations/a/b/inbound"));
        assert!(!claims(&Method::PUT, "/api/integrations/abc/inbound/x"));

        assert!(claims(&Method::POST, "/api/integrations/abc/auth/start"));
        assert!(claims(&Method::POST, "/api/integrations/abc/auth/validate"));
        // …and only for their own methods. There is no GET on `validate`.
        assert!(!claims(&Method::POST, "/api/integrations/abc/auth/status"));
        assert!(!claims(&Method::GET, "/api/integrations/abc/auth/start"));
        assert!(!claims(&Method::GET, "/api/integrations/abc/auth/validate"));
        assert!(!claims(
            &Method::DELETE,
            "/api/integrations/abc/auth/validate"
        ));
        // An id is one segment on all three.
        assert!(!claims(&Method::GET, "/api/integrations//auth/status"));
        assert!(!claims(&Method::POST, "/api/integrations/a/b/auth/start"));
        assert!(!claims(&Method::POST, "/api/integrations//auth/validate"));
        assert!(!claims(
            &Method::POST,
            "/api/integrations/a/b/auth/validate"
        ));

        // Reads that stay with Go, each for its own reason — see the header.
        // #319: a plain read of three columns; see `claims`.
        assert!(claims(&Method::GET, "/api/integrations/abc/webhook/status"));
        assert!(!claims(
            &Method::POST,
            "/api/integrations/abc/webhook/status"
        ));
        // The three that call Telegram (#319).
        assert!(claims(
            &Method::POST,
            "/api/integrations/abc/webhook/register"
        ));
        assert!(claims(
            &Method::DELETE,
            "/api/integrations/abc/webhook/register"
        ));
        assert!(claims(
            &Method::POST,
            "/api/integrations/abc/webhook/regenerate-secret"
        ));
        // …each only for the methods chi mounts.
        assert!(!claims(
            &Method::GET,
            "/api/integrations/abc/webhook/register"
        ));
        assert!(!claims(
            &Method::DELETE,
            "/api/integrations/abc/webhook/regenerate-secret"
        ));
        assert!(!claims(&Method::GET, "/api/integrations/abc/whatsapp/qr"));
        assert!(!claims(
            &Method::GET,
            "/api/integrations/abc/whatsapp/status"
        ));
        assert!(!claims(&Method::GET, "/api/integrations/abc/triggers/rid"));
        assert!(!claims(&Method::GET, "/api/integrations/"));
    }

    // ─── Writes ───────────────────────────────────────────────────────────────

    /// A database with the real schema, so the write path runs against the
    /// same tables and the same `schema_migrations` row the app has.
    fn migrated() -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().expect("temp file");
        let mut conn = Connection::open(file.path()).expect("open");
        super::super::migrate::apply(&mut conn).expect("migrate");
        file
    }

    fn body_of(answer: &super::super::Answer) -> String {
        String::from_utf8(answer.body.clone().expect("a body")).expect("utf-8")
    }

    fn stored(file: &tempfile::NamedTempFile, sql: &str) -> String {
        Connection::open(file.path())
            .expect("open")
            .query_row(sql, [], |row| row.get::<_, String>(0))
            .expect("query")
    }

    #[test]
    fn creating_an_integration_answers_201_and_stores_the_row() {
        let file = migrated();
        // A **multi-key** blob, out of alphabetical order, with a trailing-zero
        // decimal and interior whitespace. A single-key blob is a fixed point of
        // a `serde_json::Value` round trip, so it would pass even if the bytes
        // were being rebuilt — which is exactly the hole review found here.
        let answer = create(
            file.path(),
            br#"{"name":"Work","type":"telegram","enabled":true,
                 "credentials":{"zebra":"z", "bot_token":"t","rate":1.50}}"#,
        )
        .expect("create should succeed");

        assert_eq!(answer.status, axum::http::StatusCode::CREATED);
        let body = body_of(&answer);
        // Alphabetical, because Go builds the response as a map.
        assert!(
            body.starts_with(r#"{"auth_mode":"","authenticated":false,"created_at":"#),
            "{body}"
        );
        assert!(body.contains(r#""name":"Work""#), "{body}");
        assert!(body.contains(r#""type":"telegram""#), "{body}");
        // The secret is never echoed.
        assert!(
            !body.contains("bot_token"),
            "credentials must not be in the response: {body}"
        );
        // …but it is stored, verbatim: a create is the one native path that
        // necessarily handles a secret, because the caller supplies it.
        assert_eq!(
            stored(&file, "SELECT credentials FROM integrations"),
            r#"{"zebra":"z", "bot_token":"t","rate":1.50}"#,
            "Go stores the RawMessage verbatim: key order, `1.50` and the space \
             after the first comma all survive"
        );
    }

    /// `if cfg.Services == nil { cfg.Services = make(...) }`, so an omitted
    /// `services` is `{}` in both the column and the response — never `null`.
    #[test]
    fn an_omitted_services_map_becomes_an_empty_object_not_null() {
        let file = migrated();
        let answer = create(
            file.path(),
            br#"{"name":"W","type":"telegram","credentials":{"bot_token":"t"}}"#,
        )
        .expect("create");
        assert!(
            body_of(&answer).contains(r#""services":{}"#),
            "{}",
            body_of(&answer)
        );
        assert_eq!(stored(&file, "SELECT services FROM integrations"), "{}");
    }

    /// The write surface carries the same containers `Capabilities` does, so it
    /// carries the same rule (#295): a `null` service value is the zero
    /// `ServiceConfig` to Go and a `null` tool is `""`, both with no error.
    #[test]
    fn a_null_inside_services_is_a_zero_value_rather_than_a_400() {
        let file = migrated();
        let answer = create(
            file.path(),
            br#"{"name":"W","type":"telegram","credentials":{"bot_token":"t"},
                 "services":{"quiet":null,"loud":{"enabled":true,"tools":[null,"send"]}}}"#,
        )
        .expect("a body Go accepts");
        assert_eq!(answer.status, axum::http::StatusCode::CREATED);

        let stored_services = stored(&file, "SELECT services FROM integrations");
        assert!(
            stored_services.contains(r#""quiet":{"enabled":false,"tools":null}"#),
            "{stored_services}"
        );
        assert!(
            stored_services.contains(r#""tools":["","send"]"#),
            "{stored_services}"
        );

        // A whole services map that is `null` is still nil, not `{}` — the
        // nil-versus-empty distinction is untouched.
        let file = migrated();
        create(
            file.path(),
            br#"{"name":"W","type":"telegram","credentials":{"bot_token":"t"},"services":null}"#,
        )
        .expect("null map");
        assert_eq!(stored(&file, "SELECT services FROM integrations"), "{}");

        // And a wrongly-typed value still fails, which is Go's answer too —
        // including the positional arrays that `#[serde(default)]` on `tools`
        // used to admit. Dropping that attribute (redundant once `tools` is a
        // `GoList`) is what closes the short ones; `GoStruct` (#337) closes the
        // rest. `ServiceConfig` has one field without a default, so `[true]`
        // was already refused and `[true,null]` — its full length — was the
        // shape that got through and stored a row Go answers 400 to.
        for services in [
            r#"{"s":1}"#,
            r#"{"s":[]}"#,
            r#"{"s":[true]}"#,
            r#"{"s":[true,null]}"#,
            r#"{"s":[true,["send"]]}"#,
            r#"{"s":[true,null,"extra"]}"#,
        ] {
            let file = migrated();
            let body = format!(
                r#"{{"name":"W","type":"telegram","credentials":{{"bot_token":"t"}},"services":{services}}}"#
            );
            let err = create(file.path(), body.as_bytes()).unwrap_err();
            assert_eq!(
                err.status(),
                axum::http::StatusCode::BAD_REQUEST,
                "{services}"
            );
        }
    }

    /// The trigger rule's two filter lists, same rule.
    #[test]
    fn a_null_filter_element_is_an_empty_string_rather_than_a_400() {
        let file = migrated();
        seed_integration(&file, "int-1");

        let created = create_trigger_rule(
            file.path(),
            "int-1",
            br#"{"name":"R","agent_slug":"a","filter_keywords":[null,"x"],"filter_chat_ids":[null]}"#,
        )
        .expect("a body Go accepts");
        assert_eq!(created.status, axum::http::StatusCode::CREATED);
        let body = body_of(&created);
        assert!(body.contains(r#""filter_keywords":["","x"]"#), "{body}");
        assert!(body.contains(r#""filter_chat_ids":[""]"#), "{body}");
    }

    /// Jira is the only type that rewrites what it stores.
    #[test]
    fn creating_a_jira_integration_stores_the_renormalised_credentials() {
        let file = migrated();
        create(
            file.path(),
            br#"{"name":"J","type":"jira","credentials":
                 {"email":"e","extra":"dropped","site_url":"https://x.net//","api_token":"t"}}"#,
        )
        .expect("create");
        assert_eq!(
            stored(&file, "SELECT credentials FROM integrations"),
            r#"{"site_url":"https://x.net","email":"e","api_token":"t"}"#,
            "jira trims the trailing slashes, re-marshals in declaration order and drops unknown keys"
        );
    }

    #[test]
    fn name_is_checked_before_type_and_type_before_credentials() {
        let file = migrated();
        let err = create(file.path(), br#"{}"#).expect_err("empty body");
        assert!(
            err.message().contains("name is required"),
            "{}",
            err.message()
        );
        let err = create(file.path(), br#"{"name":"W"}"#).expect_err("no type");
        assert!(
            err.message().contains("type is required"),
            "{}",
            err.message()
        );
        let err =
            create(file.path(), br#"{"name":"W","type":"telegram"}"#).expect_err("no credentials");
        assert!(
            err.message().contains("credentials are empty"),
            "{}",
            err.message()
        );
    }

    // ─── The `{id}` writes (#311) ─────────────────────────────────────────────
    //
    // The literals below are Go's, captured from a live Go server built from
    // this checkout by
    // `desktop/src-tauri/tests/parity_writes.rs::the_integration_id_write_answers_match_go`,
    // which is where they are re-asked against a running sidecar rather than
    // asserted against a fixture. There is no vectors file for these: unlike
    // `local_tools_vectors.json` and its siblings, nothing here is derived from
    // a Go *function* a Go test could dump — the answers are a whole handler's,
    // so the live suite is the capture.

    /// A row the update path can be driven against, with a token and a
    /// credential distinctive enough that a leak into any assertion is obvious.
    fn seed_full_integration(file: &tempfile::NamedTempFile, id: &str, auth: Option<&str>) {
        Connection::open(file.path())
            .expect("open")
            .execute(
                "INSERT INTO integrations (id, name, type, enabled, credentials, auth, services,
                                           created_at, updated_at)
                 VALUES (?1, 'Original', 'github', 1, ?2, ?3,
                         '{\"repos\":{\"enabled\":true,\"tools\":[\"list_repos\"]}}',
                         '2026-01-01 00:00:00 +0000 UTC', '2026-01-02 00:00:00 +0000 UTC')",
                rusqlite::params![id, format!(r#"{{"pat":"{SECRET}"}}"#), auth],
            )
            .expect("seed");
    }

    #[test]
    fn updating_an_integration_answers_200_and_replaces_the_row() {
        let file = migrated();
        seed_full_integration(&file, "int-1", Some(r#"{"token":"KEEP-ME"}"#));

        let answer = update(
            file.path(),
            "int-1",
            br#"{"name":"Renamed","type":"github","enabled":false,
                 "credentials":{"zebra":"z", "pat":"new","rate":1.50},
                 "services":{"repos":{"enabled":true,"tools":["get_repo"]}}}"#,
        )
        .expect("update should succeed");

        assert_eq!(answer.status, axum::http::StatusCode::OK);
        let body = body_of(&answer);
        // Alphabetical, because Go builds the response from a map.
        assert!(
            body.starts_with(r#"{"auth_mode":"","authenticated":true,"created_at":"#),
            "{body}"
        );
        assert!(body.contains(r#""name":"Renamed""#), "{body}");
        assert!(body.contains(r#""enabled":false"#), "{body}");
        assert!(
            body.contains(r#""services":{"repos":{"enabled":true,"tools":["get_repo"]}}"#),
            "{body}"
        );
        // `created_at` is preserved from the stored row; `updated_at` is not.
        assert!(
            body.contains(r#""created_at":"2026-01-01T00:00:00Z""#),
            "{body}"
        );
        assert!(!body.contains("2026-01-02T00:00:00Z"), "{body}");
        // No secret, on either the way in or the way out. The key is quoted
        // on both sides because `has_credentials` contains the word.
        assert!(!body.contains(r#""credentials""#), "{body}");
        assert!(body.contains(r#""has_credentials":true"#), "{body}");
        assert!(!body.contains("pat"), "{body}");
        assert!(!body.contains("KEEP-ME"), "{body}");

        // The credentials column is overwritten verbatim — key order, `1.50`
        // and the space after the first comma all survive.
        assert_eq!(
            stored(&file, "SELECT credentials FROM integrations"),
            r#"{"zebra":"z", "pat":"new","rate":1.50}"#
        );
        // …and the token is untouched, because the update rewrites `auth` from
        // itself in SQL rather than reading it.
        assert_eq!(
            stored(&file, "SELECT auth FROM integrations"),
            r#"{"token":"KEEP-ME"}"#
        );
        // `created_at` is not in the upsert's `DO UPDATE SET` list at all.
        assert_eq!(
            stored(&file, "SELECT created_at FROM integrations"),
            "2026-01-01 00:00:00 +0000 UTC"
        );
    }

    /// `create` and `update` build their bodies by hand rather than re-reading
    /// the row, so `auth_mode` has to be supplied twice more — and it must say
    /// what the next `GET` will say, which for `update` is the request's blob
    /// and not the row it replaced.
    #[test]
    fn the_write_answers_report_the_auth_mode_they_just_stored() {
        let file = migrated();
        let answer = create(
            file.path(),
            br#"{"name":"S","type":"slack","enabled":true,
                 "credentials":{"auth_mode":"bot_token","bot_token":"xoxb-1"}}"#,
        )
        .expect("create");
        let body = body_of(&answer);
        assert!(
            body.starts_with(r#"{"auth_mode":"bot_token","authenticated":false,"#),
            "{body}"
        );
        let id = list(file.path()).expect("list")[0].id.clone();
        // A `GET` through the SQL projection agrees with the 201.
        assert_eq!(
            get(file.path(), &id).expect("get").unwrap().auth_mode,
            "bot_token"
        );

        // Switching mode: the answer follows the request, not the stored row.
        let answer = update(
            file.path(),
            &id,
            br#"{"name":"S","type":"slack","enabled":true,
                 "credentials":{"auth_mode":"oauth","client_id":"c","client_secret":"s"}}"#,
        )
        .expect("update");
        let body = body_of(&answer);
        assert!(
            body.starts_with(r#"{"auth_mode":"oauth","authenticated":false,"#),
            "{body}"
        );
        assert_eq!(
            get(file.path(), &id).expect("get").unwrap().auth_mode,
            "oauth"
        );

        // **#515's path, and the one that reads backwards.** A `PUT` omitting
        // `credentials` preserves the blob, and `auth_mode` lives inside it — so
        // the answer must report the *stored* mode, not the request's silence.
        // Reading it off the request here would answer `""`, and the editor
        // reopens on this field, so the next visit would show the first tab.
        let answer = update(
            file.path(),
            &id,
            br#"{"name":"Renamed","type":"slack","enabled":true}"#,
        )
        .expect("update");
        let body = body_of(&answer);
        assert!(
            body.starts_with(r#"{"auth_mode":"oauth","authenticated":false,"#),
            "{body}"
        );
        assert_eq!(
            get(file.path(), &id).expect("get").unwrap().auth_mode,
            "oauth"
        );
    }

    /// #515, and the inverse of what this test asserted until then: a `PUT`
    /// that omits the key **preserves** the secret, byte for byte.
    ///
    /// It was `a_put_that_omits_credentials_wipes_them`, pinning the store's
    /// wholesale overwrite on the reasoning that the write "has to be the one
    /// Go performs, or the two databases diverge on a column nothing else can
    /// reconcile". There is no second implementation to diverge from since
    /// #391, and what the rule was protecting was a data-loss bug: `GET`
    /// scrubs this column, so the read-then-write an edit form performs
    /// destroyed the stored credential.
    ///
    /// The fixture blob is **multi-key, out of alphabetical order, with a
    /// trailing-zero decimal and interior whitespace** for the same reason
    /// `decode_body`'s own tests use one: a single-key blob is a fixed point of
    /// every round trip that could rebuild it, so it would pass against a
    /// preservation that went through a re-serialization.
    #[test]
    fn a_put_that_omits_credentials_preserves_them() {
        let file = migrated();
        let conn = Connection::open(file.path()).expect("open");
        conn.execute(
            "INSERT INTO integrations (id, name, type, enabled, credentials, auth, services,
                                       created_at, updated_at)
             VALUES ('int-1', 'Original', 'github', 1, ?1, '{\"token\":\"t\"}', '{}',
                     '2026-01-01 00:00:00 +0000 UTC', '2026-01-02 00:00:00 +0000 UTC')",
            [r#"{"zebra":"z", "pat":"KEEP-ME","rate":1.50}"#],
        )
        .expect("seed");
        drop(conn);

        let answer =
            update(file.path(), "int-1", br#"{"name":"N","type":"github"}"#).expect("update");

        assert_eq!(
            stored(&file, "SELECT credentials FROM integrations"),
            r#"{"zebra":"z", "pat":"KEEP-ME","rate":1.50}"#,
            "an omitted credentials key must leave the column untouched"
        );
        // The rest of the row still moved, so this is preservation rather than
        // a write that did not happen.
        assert_eq!(stored(&file, "SELECT name FROM integrations"), "N");
        // And the response says a credential is there, which is the only way an
        // edit form can tell "leaving this alone keeps something" from
        // "leaving this alone keeps nothing".
        assert!(
            body_of(&answer).contains(r#""has_credentials":true"#),
            "{}",
            body_of(&answer)
        );
    }

    /// The other two arms of the three-valued field. Both are a `Some`, so both
    /// are stored verbatim — there is no clear sentinel, because "replace with
    /// what you sent" needs none, and both spellings read as empty.
    #[test]
    fn an_explicit_empty_credentials_clears_the_stored_one() {
        for (body, want) in [
            (
                br#"{"name":"N","type":"github","credentials":{}}"#.as_slice(),
                "{}",
            ),
            (
                br#"{"name":"N","type":"github","credentials":null}"#.as_slice(),
                "null",
            ),
        ] {
            let file = migrated();
            seed_full_integration(&file, "int-1", Some(r#"{"token":"t"}"#));

            let answer = update(file.path(), "int-1", body).expect("update");

            assert_eq!(
                stored(&file, "SELECT credentials FROM integrations"),
                want,
                "an explicit {want} must replace the stored blob"
            );
            assert!(
                body_of(&answer).contains(r#""has_credentials":false"#),
                "{}",
                body_of(&answer)
            );
        }
    }

    /// The integration twin of
    /// `gateway::config::tests::a_scrubbed_read_written_straight_back_preserves_the_stored_key`,
    /// and the shape that matters: it drives the **real** `GET` body back
    /// through the `PUT` rather than a hand-written approximation of it, so it
    /// fails if the read ever starts emitting a `credentials` key the write
    /// would then honour as an empty blob.
    ///
    /// This is the user-facing bug in one test: open an integration, change its
    /// name, save. It fails on the revert.
    #[test]
    fn a_scrubbed_read_written_straight_back_preserves_the_stored_credential() {
        let file = migrated();
        seed_full_integration(&file, "int-1", Some(r#"{"token":"t"}"#));
        let before = stored(&file, "SELECT credentials FROM integrations");
        assert!(before.contains(SECRET), "the fixture must seed a secret");

        // Exactly what the edit form has: the scrubbed read, with one field
        // edited and nothing else touched.
        let read = get(file.path(), "int-1").expect("get").expect("a row");
        let mut round_trip: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(&super::super::gojson::to_vec(&read).expect("encode"))
                .expect("decode");
        assert!(
            !round_trip.contains_key("credentials"),
            "the read must not carry the column at all: {round_trip:?}"
        );
        round_trip.insert("name".into(), serde_json::json!("Renamed"));

        update(
            file.path(),
            "int-1",
            &serde_json::to_vec(&round_trip).expect("encode request"),
        )
        .expect("update");

        assert_eq!(
            stored(&file, "SELECT credentials FROM integrations"),
            before,
            "renaming an integration destroyed its credential"
        );
        assert_eq!(stored(&file, "SELECT name FROM integrations"), "Renamed");
    }

    /// The reload is **outside** the credentials branch, so neither arm can
    /// skip it.
    ///
    /// This is the hazard #515's two-statement split introduces and nothing
    /// else would report: a hosted MCP server closes over the credential it was
    /// started with, so an update that persists a *replaced* token without
    /// reloading leaves the revoked one answering `tools/call` for the life of
    /// the process — a 200 saying the save worked. Moving `reload_blocking`
    /// into the `Some` arm even *reads* like a tightening ("only reload when
    /// the credential changed"), and it is the exact inverse: it is the replace
    /// path that must reload.
    ///
    /// Asserted against the source because `reload_blocking` is
    /// `block_on_detached` fire-and-forget with no observable effect on a
    /// database this test could inspect — the same reason
    /// `lib.rs`'s startup-ordering guards read their own file. It is a
    /// structural claim, and structure is what the source shows.
    #[test]
    fn the_registry_reload_is_not_inside_either_credentials_arm() {
        const SOURCE: &str = include_str!("integrations.rs");
        let update_fn = SOURCE
            .split_once("fn update(db_path: &Path, id: &str, body: &[u8])")
            .expect("update is still spelled this way")
            .1;
        let body = &update_fn[..update_fn.find("fn delete(").expect("delete follows update")];

        let branch = body
            .find("match credentials {")
            .expect("the three-valued branch");
        let reload = body
            .find("registry::reload_blocking(db_path, id);")
            .expect("the reload");
        assert!(
            reload > branch,
            "the reload must follow the branch, not precede it"
        );
        // Between them there must be the branch's own closing `.map_err(...)?`
        // and the `drop(conn)` — i.e. the reload is at the function's top
        // level. The cheap structural proxy: exactly one `reload_blocking`
        // call, so it cannot have been duplicated into both arms either.
        assert_eq!(
            body.matches("registry::reload_blocking").count(),
            1,
            "one unconditional reload, not one per arm"
        );
        let between = &body[branch..reload];
        assert!(
            between.contains("drop(conn);"),
            "the reload sits after the write completes, outside the match"
        );
    }

    /// [`has_app_token_sql`] and [`stores_an_app_token`] are one rule in two
    /// languages, so they are held to each other over the shapes a stored blob
    /// really takes — the same guarantee, and the same trap, as
    /// [`the_two_has_credentials_rules_agree`] one test below.
    ///
    /// The interesting rows are the ones each side could get wrong alone: a
    /// blob that is not JSON at all (SQLite's `json_extract` **raises** rather
    /// than answering `NULL`, which is why the `CASE` is nested), a JSON `null`
    /// under the key, a non-string value, and a token that is only whitespace.
    #[test]
    fn the_two_has_app_token_rules_agree() {
        let file = migrated();
        let conn = Connection::open(file.path()).expect("open");
        let shapes = [
            "",
            "null",
            "{}",
            "not json at all",
            r#"{"app_token":null}"#,
            r#"{"app_token":""}"#,
            r#"{"app_token":"   "}"#,
            r#"{"app_token":"\t\n"}"#,
            // Not a string: both sides must say "no token" rather than each
            // guessing what a number means.
            r#"{"app_token":7}"#,
            r#"{"app_token":["xapp-1"]}"#,
            r#"{"app_token":"xapp-1"}"#,
            r#"{"app_token":" xapp-1 "}"#,
            // The prefix is `validate_slack`'s business, not this rule's: a row
            // stored before that check existed still has a token.
            r#"{"app_token":"xoxb-not-an-app-token"}"#,
            r#"{"auth_mode":"bot_token","bot_token":"xoxb-1"}"#,
            "[]",
            "0",
        ];
        for (n, shape) in shapes.iter().enumerate() {
            conn.execute(
                "INSERT INTO integrations (id, name, type, enabled, credentials, auth, services,
                                           created_at, updated_at)
                 VALUES (?1, 'n', 'slack', 1, ?2, NULL, '{}',
                         '2026-01-01 00:00:00 +0000 UTC', '2026-01-01 00:00:00 +0000 UTC')",
                rusqlite::params![format!("app-row-{n}"), shape],
            )
            .expect("seed");
            let in_sql: i64 = conn
                .query_row(
                    &format!(
                        "SELECT {} FROM integrations WHERE id = ?1",
                        has_app_token_sql()
                    ),
                    [format!("app-row-{n}")],
                    |row| row.get(0),
                )
                .expect("query");
            assert_eq!(
                in_sql != 0,
                stores_an_app_token(shape),
                "the two rules disagree about {shape:?}"
            );
        }
    }

    /// The token itself never reaches the wire, asserted over the **response
    /// bytes** of both reads rather than over a struct field — a field-level
    /// check only proves the fields the test already knows about, which is the
    /// same reason `no_write_response_carries_a_credential_either` reads bytes.
    #[test]
    fn a_scrubbed_read_never_carries_the_app_token() {
        const APP_TOKEN: &str = "xapp-1-SUPER-SECRET-APP-TOKEN";
        let file = migrated();
        Connection::open(file.path())
            .expect("open")
            .execute(
                "INSERT INTO integrations (id, name, type, enabled, credentials, auth, services,
                                           created_at, updated_at)
                 VALUES ('s', 'S', 'slack', 1, ?1, NULL, '{}',
                         '2026-01-01 00:00:00 +0000 UTC', '2026-01-01 00:00:00 +0000 UTC')",
                [format!(
                    r#"{{"auth_mode":"bot_token","bot_token":"xoxb-1","app_token":"{APP_TOKEN}"}}"#
                )],
            )
            .expect("seed");

        let one = get(file.path(), "s").expect("get").expect("a row");
        assert!(one.has_app_token, "the boolean is what leaves SQLite");
        for encoded in [
            String::from_utf8(super::super::gojson::to_vec(&one).expect("encode")).expect("utf8"),
            String::from_utf8(
                super::super::gojson::to_vec(&list(file.path()).expect("list")).expect("encode"),
            )
            .expect("utf8"),
        ] {
            assert!(
                !encoded.contains(APP_TOKEN),
                "the app token reached the wire: {encoded}"
            );
            assert!(!encoded.contains("xapp-"), "{encoded}");
            assert!(!encoded.contains(r#""app_token""#), "{encoded}");
        }
    }

    /// A row that predates #566 reads back with the four new keys at their zero
    /// values — the migration backfills nothing, and nothing here invents a
    /// default that would make an old row look configured.
    #[test]
    fn a_row_written_before_the_inbound_columns_reads_back_empty() {
        let file = fixture();
        let row = get(file.path(), "zulu-int").expect("get").expect("a row");
        assert!(!row.has_app_token);
        assert!(!row.inbound_enabled);
        assert_eq!(row.inbound_status, "");
        assert_eq!(row.inbound_error, "");
    }

    /// Every refusal happens **before** the `UPDATE`, so none of them describes
    /// a row that was half changed — the write-path rule in `writes.rs`.
    #[test]
    fn the_inbound_switch_refuses_before_it_writes() {
        let file = migrated();
        let conn = Connection::open(file.path()).expect("open");
        for (id, integration_type, credentials) in [
            (
                "no-token",
                "slack",
                r#"{"auth_mode":"bot_token","bot_token":"xoxb-1"}"#,
            ),
            ("github", "github", r#"{"personal_access_token":"ghp_x"}"#),
            ("tg-no-token", "telegram", r#"{"bot_token":"  "}"#),
        ] {
            conn.execute(
                "INSERT INTO integrations (id, name, type, enabled, credentials, auth, services,
                                           created_at, updated_at)
                 VALUES (?1, ?1, ?2, 1, ?3, NULL, '{}',
                         '2026-01-01 00:00:00 +0000 UTC', '2026-01-01 00:00:00 +0000 UTC')",
                rusqlite::params![id, integration_type, credentials],
            )
            .expect("seed");
        }

        let unknown = update_inbound(file.path(), "nope", br#"{"enabled":true}"#).expect_err("404");
        assert_eq!(unknown.status(), axum::http::StatusCode::NOT_FOUND);

        let wrong_type =
            update_inbound(file.path(), "github", br#"{"enabled":true}"#).expect_err("400");
        assert_eq!(wrong_type.status(), axum::http::StatusCode::BAD_REQUEST);

        let no_bot_token =
            update_inbound(file.path(), "tg-no-token", br#"{"enabled":true}"#).expect_err("422");
        assert_eq!(
            no_bot_token.status(),
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );
        assert!(
            no_bot_token.message().contains("bot_token"),
            "the 422 must name the field: {}",
            no_bot_token.message()
        );
        assert!(
            !get(file.path(), "tg-no-token")
                .expect("get")
                .expect("a row")
                .inbound_enabled
        );

        let no_token =
            update_inbound(file.path(), "no-token", br#"{"enabled":true}"#).expect_err("422");
        assert_eq!(
            no_token.status(),
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );
        assert!(
            no_token.message().contains("app_token"),
            "the 422 must name the field: {}",
            no_token.message()
        );

        // Nothing was written by any of the four.
        assert!(
            !get(file.path(), "no-token")
                .expect("get")
                .expect("a row")
                .inbound_enabled
        );

        // Disabling a row with no app token is still allowed: a credential that
        // was later scrubbed must not leave the switch stuck on.
        update_inbound(file.path(), "no-token", br#"{"enabled":false}"#).expect("disable");
    }

    /// The whole round trip: enable, and the next read says so.
    #[test]
    fn enabling_inbound_shows_on_the_next_read() {
        super::super::writes::testlog::install();
        let file = migrated();
        Connection::open(file.path())
            .expect("open")
            .execute(
                "INSERT INTO integrations (id, name, type, enabled, credentials, auth, services,
                                           created_at, updated_at)
                 VALUES ('s', 'S', 'slack', 1, ?1, NULL, '{}',
                         '2026-01-01 00:00:00 +0000 UTC', '2026-01-01 00:00:00 +0000 UTC')",
                [r#"{"auth_mode":"bot_token","bot_token":"xoxb-1","app_token":"xapp-1-abc"}"#],
            )
            .expect("seed");

        let answer = update_inbound(file.path(), "s", br#"{"enabled":true}"#).expect("enable");
        assert_eq!(body_of(&answer), "{\"inbound_enabled\":true}\n");
        let row = get(file.path(), "s").expect("get").expect("a row");
        assert!(row.inbound_enabled);
        assert!(row.has_app_token);
        // The switch owns one column. `updated_at` belongs to the integration
        // write, and the two state columns beside it belong to the worker.
        assert_eq!(
            String::from_utf8(super::super::gojson::to_vec(&row.updated_at).expect("encode"))
                .expect("utf8"),
            "\"2026-01-01T00:00:00Z\"\n"
        );
        assert_eq!(row.inbound_status, "");
        assert_eq!(row.inbound_error, "");

        // `service_log_convention`'s shape, and the line the UI's own log view
        // is read for.
        super::super::writes::testlog::assert_info_once(
            r#"integration inbound updated id="s" enabled=true"#,
        );

        update_inbound(file.path(), "s", br#"{"enabled":false}"#).expect("disable");
        assert!(
            !get(file.path(), "s")
                .expect("get")
                .expect("a row")
                .inbound_enabled
        );
    }

    /// #515's three-valued `credentials` contract covers `app_token` too: a
    /// `PUT` that omits the blob preserves it, and the response must say so or
    /// the Integrations switch reads as unusable after any unrelated rename.
    #[test]
    fn a_put_that_omits_credentials_preserves_the_app_token() {
        let file = migrated();
        let created = create(
            file.path(),
            br#"{"name":"S","type":"slack","credentials":{"auth_mode":"bot_token",
                 "bot_token":"xoxb-1","app_token":"xapp-1-abc"}}"#,
        )
        .expect("create");
        let id = serde_json::from_str::<serde_json::Value>(&body_of(&created)).expect("json")["id"]
            .as_str()
            .expect("an id")
            .to_string();
        assert!(
            body_of(&created).contains(r#""has_app_token":true"#),
            "{}",
            body_of(&created)
        );

        let renamed = update(file.path(), &id, br#"{"name":"R","type":"slack"}"#).expect("update");
        assert!(
            body_of(&renamed).contains(r#""has_app_token":true"#),
            "{}",
            body_of(&renamed)
        );
        assert!(
            get(file.path(), &id)
                .expect("get")
                .expect("a row")
                .has_app_token
        );

        // …and a blob that *is* sent replaces it, app token included — which
        // is the transition that has to take the switch with it.
        update_inbound(file.path(), &id, br#"{"enabled":true}"#).expect("enable");
        assert!(
            get(file.path(), &id)
                .expect("get")
                .expect("a row")
                .inbound_enabled
        );

        let replaced = update(
            file.path(),
            &id,
            br#"{"name":"R","type":"slack",
                 "credentials":{"auth_mode":"bot_token","bot_token":"xoxb-2"}}"#,
        )
        .expect("update");
        assert!(
            body_of(&replaced).contains(r#""has_app_token":false"#),
            "{}",
            body_of(&replaced)
        );
        // The 422 on `update_inbound` is worth nothing if this write can reach
        // the state it refuses, so the replace clears the switch — and the
        // response says so rather than echoing the old value.
        assert!(
            body_of(&replaced).contains(r#""inbound_enabled":false"#),
            "{}",
            body_of(&replaced)
        );
        assert!(
            !get(file.path(), &id)
                .expect("get")
                .expect("a row")
                .inbound_enabled
        );

        // A blob that keeps the token leaves the switch where it was, and so
        // does a `PUT` that omits `credentials` entirely.
        update(
            file.path(),
            &id,
            br#"{"name":"R","type":"slack",
                 "credentials":{"auth_mode":"bot_token","bot_token":"xoxb-3",
                                "app_token":"xapp-1-abc"}}"#,
        )
        .expect("update");
        update_inbound(file.path(), &id, br#"{"enabled":true}"#).expect("enable");
        let renamed_again =
            update(file.path(), &id, br#"{"name":"R2","type":"slack"}"#).expect("update");
        assert!(
            body_of(&renamed_again).contains(r#""inbound_enabled":true"#),
            "{}",
            body_of(&renamed_again)
        );
        assert!(
            get(file.path(), &id)
                .expect("get")
                .expect("a row")
                .inbound_enabled
        );

        // A change between the two inbound types clears it too (#676): the
        // switch was turned on for the other transport.
        let to_telegram =
            update(file.path(), &id, br#"{"name":"R2","type":"telegram"}"#).expect("update");
        assert!(
            body_of(&to_telegram).contains(r#""inbound_enabled":false"#),
            "{}",
            body_of(&to_telegram)
        );
        update(
            file.path(),
            &id,
            br#"{"name":"R2","type":"slack",
                 "credentials":{"auth_mode":"bot_token","bot_token":"xoxb-3",
                                "app_token":"xapp-1-abc"}}"#,
        )
        .expect("update");
        update_inbound(file.path(), &id, br#"{"enabled":true}"#).expect("enable");

        // A type change strands the switch just as surely: `update_inbound`
        // answers 400 for a type with no inbound transport **whichever way** it
        // is being moved, so a row that leaves `slack` with the switch on could
        // never be turned off again. Both arms clear it — this `PUT` omits
        // `credentials` on purpose, because that arm assigns fewer columns and
        // was the one that missed it.
        let retyped =
            update(file.path(), &id, br#"{"name":"R2","type":"github"}"#).expect("update");
        assert!(
            body_of(&retyped).contains(r#""inbound_enabled":false"#),
            "{}",
            body_of(&retyped)
        );
        assert!(
            !get(file.path(), &id)
                .expect("get")
                .expect("a row")
                .inbound_enabled
        );
        assert_eq!(
            update_inbound(file.path(), &id, br#"{"enabled":false}"#)
                .expect_err("400")
                .status(),
            axum::http::StatusCode::BAD_REQUEST,
            "the 400 is unconditional, which is why the write above has to clear the column"
        );
    }

    /// The switch on a Telegram row (#676): it needs a stored bot token to turn
    /// on, and a `PUT` that replaces the blob with one holding none turns it
    /// off, exactly as the Slack row's app token does.
    #[test]
    fn the_inbound_switch_follows_a_telegram_rows_bot_token() {
        let file = migrated();
        let created = create(
            file.path(),
            br#"{"name":"T","type":"telegram","credentials":{"bot_token":"123:abc"}}"#,
        )
        .expect("create");
        let id = serde_json::from_str::<serde_json::Value>(&body_of(&created)).expect("json")["id"]
            .as_str()
            .expect("an id")
            .to_string();
        let enabled = |file: &tempfile::NamedTempFile| {
            get(file.path(), &id)
                .expect("get")
                .expect("a row")
                .inbound_enabled
        };

        let answer = update_inbound(file.path(), &id, br#"{"enabled":true}"#).expect("enable");
        assert_eq!(body_of(&answer), "{\"inbound_enabled\":true}\n");
        assert!(enabled(&file));

        // A rename omits `credentials`, so the token and the switch both stay.
        let renamed =
            update(file.path(), &id, br#"{"name":"T2","type":"telegram"}"#).expect("update");
        assert!(
            body_of(&renamed).contains(r#""inbound_enabled":true"#),
            "{}",
            body_of(&renamed)
        );
        // …and so does a blob that still holds a bot token.
        update(
            file.path(),
            &id,
            br#"{"name":"T2","type":"telegram","credentials":{"bot_token":"456:def"}}"#,
        )
        .expect("update");
        assert!(enabled(&file));

        // A blob with no bot token takes the switch with it.
        let emptied = update(
            file.path(),
            &id,
            br#"{"name":"T2","type":"telegram","credentials":{"bot_token":""}}"#,
        )
        .expect("update");
        assert!(
            body_of(&emptied).contains(r#""inbound_enabled":false"#),
            "{}",
            body_of(&emptied)
        );
        assert!(!enabled(&file));
        // Off is always allowed, token or not.
        update_inbound(file.path(), &id, br#"{"enabled":false}"#).expect("disable");
    }

    /// One rule, two spellings — [`has_credentials_sql`] and
    /// [`stores_a_credential`] — because the write path knows the bytes it just
    /// stored and must not re-read a column this module is not allowed to
    /// select. Drift between them is a response that lies about whether a
    /// secret is there, so it is asserted rather than assumed.
    #[test]
    fn the_two_has_credentials_rules_agree() {
        let file = migrated();
        let conn = Connection::open(file.path()).expect("open");
        let shapes = [
            "",
            "null",
            "{}",
            " {} ",
            "\n",
            "\t{}\r\n",
            // A NO-BREAK SPACE, which `str::trim` removes and SQLite's
            // `TRIM(X, Y)` does not — so both sides must call this one a
            // credential, and neither may quietly widen its trim set.
            "\u{a0}",
            r#"{"pat":"x"}"#,
            r#"{"pat":""}"#,
            "[]",
            "0",
        ];
        for (n, shape) in shapes.iter().enumerate() {
            conn.execute(
                "INSERT INTO integrations (id, name, type, enabled, credentials, auth, services,
                                           created_at, updated_at)
                 VALUES (?1, 'n', 'github', 1, ?2, NULL, '{}',
                         '2026-01-01 00:00:00 +0000 UTC', '2026-01-01 00:00:00 +0000 UTC')",
                rusqlite::params![format!("row-{n}"), shape],
            )
            .expect("seed");
            let in_sql: i64 = conn
                .query_row(
                    &format!(
                        "SELECT {} FROM integrations WHERE id = ?1",
                        has_credentials_sql()
                    ),
                    [format!("row-{n}")],
                    |row| row.get(0),
                )
                .expect("query");
            assert_eq!(
                in_sql != 0,
                stores_a_credential(shape),
                "the two rules disagree about {shape:?}"
            );
        }
    }

    /// `Update` does **not** default a nil services map the way `Create` does,
    /// so an omitted `services` is the literal `null` in the column and in the
    /// response — where a create would have said `{}`.
    #[test]
    fn an_omitted_services_map_stays_null_on_an_update() {
        let file = migrated();
        seed_full_integration(&file, "int-1", None);

        let answer =
            update(file.path(), "int-1", br#"{"name":"N","type":"github"}"#).expect("update");
        assert!(
            body_of(&answer).contains(r#""services":null"#),
            "{}",
            body_of(&answer)
        );
        assert_eq!(stored(&file, "SELECT services FROM integrations"), "null");

        // An empty object is still an empty object, which is the distinction a
        // `null`-defaulting port would lose.
        let answer = update(
            file.path(),
            "int-1",
            br#"{"name":"N","type":"github","services":{}}"#,
        )
        .expect("update");
        assert!(
            body_of(&answer).contains(r#""services":{}"#),
            "{}",
            body_of(&answer)
        );
        assert_eq!(stored(&file, "SELECT services FROM integrations"), "{}");
    }

    /// The `auth` round trip's two non-token spellings. `Save` writes `authJSON`,
    /// which is nil unless `IsAuthenticated()` — so a column holding `''` or the
    /// literal four bytes `null` becomes SQL `NULL`, and `authenticated` is
    /// false either way.
    #[test]
    fn an_unauthenticated_row_stays_unauthenticated_and_its_auth_column_becomes_null() {
        for stored_auth in [None, Some("null"), Some("")] {
            let file = migrated();
            seed_full_integration(&file, "int-1", stored_auth);

            let answer =
                update(file.path(), "int-1", br#"{"name":"N","type":"github"}"#).expect("update");
            assert!(
                body_of(&answer).contains(r#""authenticated":false"#),
                "{stored_auth:?}: {}",
                body_of(&answer)
            );
            let after: Option<String> = Connection::open(file.path())
                .expect("open")
                .query_row("SELECT auth FROM integrations", [], |row| row.get(0))
                .expect("query");
            assert_eq!(after, None, "{stored_auth:?}: auth must be SQL NULL");
        }
    }

    /// **No credential validation on update.** `validateIntegrationCredentials`
    /// is `Create`'s and `Create`'s only, so every one of these is a 200 to Go —
    /// including an empty name and an empty type, which a create refuses with a
    /// 422.
    #[test]
    fn an_update_validates_nothing_a_create_would_have_refused() {
        for body in [
            &br#"{}"#[..],
            br#"{"name":"","type":""}"#,
            br#"{"name":"N","type":"github","credentials":{}}"#,
            br#"{"name":"N","type":"github","credentials":"not an object"}"#,
            br#"{"name":"N","type":"jira","credentials":{"site_url":"nonsense"}}"#,
            br#"{"name":"N","type":"github","credentials":null}"#,
        ] {
            let file = migrated();
            seed_full_integration(&file, "int-1", None);
            let answer = update(file.path(), "int-1", body)
                .unwrap_or_else(|e| panic!("{body:?} must be accepted, got {:?}", e.message()));
            assert_eq!(answer.status, axum::http::StatusCode::OK, "{body:?}");
        }
    }

    #[test]
    fn a_malformed_body_is_400_and_a_missing_row_is_404() {
        let file = migrated();
        seed_full_integration(&file, "int-1", None);

        // The decode comes first, so a malformed body aimed at a missing row is
        // a 400 rather than a 404 — the order Go's handler has.
        let err = update(file.path(), "nope", b"not json at all").expect_err("malformed");
        assert_eq!(err.status(), axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(err.message(), "invalid JSON body");

        let err = update(file.path(), "nope", br#"{"name":"N"}"#).expect_err("missing");
        assert_eq!(err.status(), axum::http::StatusCode::NOT_FOUND);
        assert_eq!(err.message(), r#"integration "nope" not found"#);

        let err = delete(file.path(), "nope").expect_err("missing");
        assert_eq!(err.status(), axum::http::StatusCode::NOT_FOUND);
        assert_eq!(err.message(), r#"integration "nope" not found"#);
    }

    #[test]
    fn deleting_an_integration_answers_204_with_no_body_and_removes_the_row() {
        let file = migrated();
        seed_full_integration(&file, "int-1", Some(r#"{"token":"t"}"#));

        let answer = delete(file.path(), "int-1").expect("delete");
        assert_eq!(answer.status, axum::http::StatusCode::NO_CONTENT);
        assert!(
            answer.body.is_none(),
            "a 204 carries no body and no Content-Type"
        );
        assert!(get(file.path(), "int-1").expect("get").is_none());
    }

    /// A row whose MCP server this build cannot host must be declined rather
    /// than written, because nothing here can fire the `Reload`/`Stop` it
    /// needs. WhatsApp is the case that makes this more than tidiness:
    /// its "server" is a live whatsmeow connection registered in a package
    /// global that the status, reconnect and QR endpoints read, so a missed
    /// reload strands a socket and a paired client that never connects.
    #[test]
    fn a_write_for_a_type_this_build_cannot_host_is_declined_without_touching_the_row() {
        // `whatsapp` alone since #313 landed google — and it is the case that
        // makes this more than tidiness, per the doc comment above.
        {
            let integration_type = "whatsapp";
            let file = migrated();
            Connection::open(file.path())
                .expect("open")
                .execute(
                    "INSERT INTO integrations (id, name, type, enabled, credentials, auth,
                                               services, created_at, updated_at)
                     VALUES ('int-1', 'Original', ?1, 1, ?2, '{\"token\":\"KEEP-ME\"}', '{}',
                             '2026-01-01 00:00:00 +0000 UTC', '2026-01-02 00:00:00 +0000 UTC')",
                    rusqlite::params![integration_type, format!(r#"{{"pat":"{SECRET}"}}"#)],
                )
                .expect("seed");

            for err in [
                update(
                    file.path(),
                    "int-1",
                    br#"{"name":"Renamed","type":"github","enabled":false}"#,
                )
                .expect_err("must decline"),
                delete(file.path(), "int-1").expect_err("must decline"),
            ] {
                assert!(
                    matches!(err, WriteError::Fallback(_)),
                    "{integration_type}: {err:?}"
                );
            }

            // **Nothing was written**, so the 500 is honest: a partial write
            // behind it would be reported as a failure that half-happened —
            // the invariant in `writes.rs`.
            assert_eq!(stored(&file, "SELECT name FROM integrations"), "Original");
            assert_eq!(
                stored(&file, "SELECT type FROM integrations"),
                integration_type
            );
            assert_eq!(
                stored(&file, "SELECT CAST(enabled AS TEXT) FROM integrations"),
                "1"
            );
            assert_eq!(
                stored(&file, "SELECT credentials FROM integrations"),
                format!(r#"{{"pat":"{SECRET}"}}"#)
            );
            assert_eq!(
                stored(&file, "SELECT updated_at FROM integrations"),
                "2026-01-02 00:00:00 +0000 UTC"
            );
        }

        // …and the one type this process does host is served natively.
        let file = migrated();
        seed_full_integration(&file, "int-1", Some(r#"{"token":"t"}"#));
        assert_eq!(
            update(file.path(), "int-1", br#"{"name":"N","type":"github"}"#)
                .expect("github is ours")
                .status,
            axum::http::StatusCode::OK
        );
        assert_eq!(
            delete(file.path(), "int-1").expect("github is ours").status,
            axum::http::StatusCode::NO_CONTENT
        );
    }

    /// `created_at` comes out of the database, so unlike the timestamps this
    /// process formats itself it can genuinely fail to parse — and its
    /// `Fallback` therefore has to happen **before** the `UPDATE`, or the 500
    /// would be reporting a write that had already landed.
    #[test]
    fn an_unparseable_created_at_fails_before_anything_is_written() {
        let file = migrated();
        Connection::open(file.path())
            .expect("open")
            .execute(
                "INSERT INTO integrations (id, name, type, enabled, credentials, auth, services,
                                           created_at, updated_at)
                 VALUES ('int-1', 'Original', 'github', 1, '{}', NULL, '{}',
                         'not a timestamp', '2026-01-02 00:00:00 +0000 UTC')",
                [],
            )
            .expect("seed");

        let err = update(
            file.path(),
            "int-1",
            br#"{"name":"Renamed","type":"github"}"#,
        )
        .expect_err("an unparseable stored timestamp fails");
        assert!(matches!(err, WriteError::Fallback(_)), "{err:?}");

        assert_eq!(stored(&file, "SELECT name FROM integrations"), "Original");
        assert_eq!(
            stored(&file, "SELECT updated_at FROM integrations"),
            "2026-01-02 00:00:00 +0000 UTC",
            "the row must be untouched: Go re-runs the whole PUT"
        );
    }

    /// A Slack row, for the rule tests that are about the write itself: their
    /// bodies name no channel, which Slack allows and Telegram refuses (#674).
    fn seed_integration(file: &tempfile::NamedTempFile, id: &str) {
        seed_integration_of(file, id, "slack");
    }

    fn seed_integration_of(file: &tempfile::NamedTempFile, id: &str, kind: &str) {
        Connection::open(file.path())
            .expect("open")
            .execute(
                "INSERT INTO integrations (id, name, type, enabled, credentials, services,
                                           created_at, updated_at)
                 VALUES (?1, 'n', ?2, 1, '{}', '{}', '2026-01-01 00:00:00 +0000 UTC',
                         '2026-01-01 00:00:00 +0000 UTC')",
                [id, kind],
            )
            .expect("seed");
    }

    /// Every body that names no usable chat, and the message each is refused
    /// with. The first four are "unset"; the rest name something that is not a
    /// chat id the dispatcher could ever compare equal to.
    fn refused_sender_lists() -> Vec<(&'static str, String)> {
        let required =
            "at least one chat id is required: a Telegram rule answers only the chats it lists";
        let not_numeric =
            |chat: &str| format!("chat id {chat:?} is not a numeric Telegram chat id");
        vec![
            (r#"{"agent_slug":"a","enabled":true}"#, required.to_string()),
            (
                r#"{"agent_slug":"a","enabled":true,"filter_chat_ids":null}"#,
                required.to_string(),
            ),
            (
                r#"{"agent_slug":"a","enabled":true,"filter_chat_ids":[]}"#,
                required.to_string(),
            ),
            (
                r#"{"agent_slug":"a","enabled":false,"filter_chat_ids":[]}"#,
                required.to_string(),
            ),
            (
                r#"{"agent_slug":"a","filter_chat_ids":[null]}"#,
                not_numeric(""),
            ),
            (
                r#"{"agent_slug":"a","filter_chat_ids":["42",""]}"#,
                not_numeric(""),
            ),
            (
                r#"{"agent_slug":"a","filter_chat_ids":["*"]}"#,
                not_numeric("*"),
            ),
            (
                r#"{"agent_slug":"a","filter_chat_ids":["@me"]}"#,
                not_numeric("@me"),
            ),
            (
                r#"{"agent_slug":"a","filter_chat_ids":["+42"]}"#,
                not_numeric("+42"),
            ),
            (
                r#"{"agent_slug":"a","filter_chat_ids":["042"]}"#,
                not_numeric("042"),
            ),
            (
                r#"{"agent_slug":"a","filter_chat_ids":[" 42"]}"#,
                not_numeric(" 42"),
            ),
        ]
    }

    fn assert_refused_on_senders(err: &WriteError, want: &str, body: &str) {
        assert_eq!(
            err.status(),
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "{body}"
        );
        assert_eq!(
            err.message(),
            format!(r#"validation error for "filter_chat_ids": {want}"#),
            "{body}"
        );
    }

    /// #674, the create: a Telegram rule that lists no chat is refused on the
    /// field, and nothing is stored.
    #[test]
    fn a_telegram_rule_that_lists_no_chat_cannot_be_created() {
        let file = migrated();
        seed_integration_of(&file, "tg", "telegram");
        for (body, want) in refused_sender_lists() {
            let err = create_trigger_rule(file.path(), "tg", body.as_bytes())
                .expect_err("no allowed chat");
            assert_refused_on_senders(&err, &want, body);
        }
        assert_eq!(
            stored(&file, "SELECT CAST(COUNT(*) AS TEXT) FROM trigger_rules"),
            "0"
        );
    }

    /// #674, the update: the same refusal, and the stored rule keeps the list
    /// it had. The write is replace, so a body that omits the key would
    /// otherwise clear it.
    #[test]
    fn a_telegram_rule_cannot_be_updated_into_listing_no_chat() {
        let file = migrated();
        seed_integration_of(&file, "tg", "telegram");
        create_trigger_rule(
            file.path(),
            "tg",
            br#"{"agent_slug":"a","enabled":true,"filter_chat_ids":["42"]}"#,
        )
        .expect("create");
        let id = stored(&file, "SELECT id FROM trigger_rules");

        for (body, want) in refused_sender_lists() {
            let err = update_trigger_rule(file.path(), "tg", &id, body.as_bytes())
                .expect_err("no allowed chat");
            assert_refused_on_senders(&err, &want, body);
            assert_eq!(
                stored(
                    &file,
                    "SELECT filter_chat_ids || '/' || enabled FROM trigger_rules"
                ),
                r#"["42"]/1"#,
                "{body}"
            );
        }
    }

    /// #674, the allowed case: a list of canonical chat ids is stored as sent,
    /// negative group ids included.
    #[test]
    fn a_telegram_rule_that_lists_its_chats_is_stored() {
        let file = migrated();
        seed_integration_of(&file, "tg", "telegram");
        let created = create_trigger_rule(
            file.path(),
            "tg",
            br#"{"agent_slug":"a","enabled":true,"filter_chat_ids":["42","-1001234567890"]}"#,
        )
        .expect("create");
        assert_eq!(created.status, axum::http::StatusCode::CREATED);
        let body = body_of(&created);
        assert!(
            body.contains(r#""filter_chat_ids":["42","-1001234567890"]"#),
            "{body}"
        );

        let id = stored(&file, "SELECT id FROM trigger_rules");
        update_trigger_rule(
            file.path(),
            "tg",
            &id,
            br#"{"agent_slug":"a","enabled":true,"filter_chat_ids":["7"]}"#,
        )
        .expect("update");
        assert_eq!(
            stored(&file, "SELECT filter_chat_ids FROM trigger_rules"),
            r#"["7"]"#
        );
    }

    /// A rule stored before the requirement, as migration 51 leaves it: off,
    /// with no list. The row's on/off switch posts the stored rule back with
    /// `enabled` flipped, and that is refused until the rule lists a chat.
    #[test]
    fn a_stored_telegram_rule_with_no_chat_cannot_be_turned_on() {
        let file = migrated();
        seed_integration_of(&file, "tg", "telegram");
        Connection::open(file.path())
            .expect("open")
            .execute(
                "INSERT INTO trigger_rules
                    (id, integration_id, name, agent_slug, enabled, filter_chat_ids,
                     created_at, updated_at)
                 VALUES ('old', 'tg', 'Old', 'a', 0, '[]',
                         '2026-01-01 00:00:00 +0000 UTC', '2026-01-01 00:00:00 +0000 UTC')",
                [],
            )
            .expect("seed rule");

        let body = r#"{"name":"Old","agent_slug":"a","enabled":true,"filter_chat_ids":null}"#;
        let err = update_trigger_rule(file.path(), "tg", "old", body.as_bytes())
            .expect_err("still lists no chat");
        assert_refused_on_senders(
            &err,
            "at least one chat id is required: a Telegram rule answers only the chats it lists",
            body,
        );
        assert_eq!(
            stored(&file, "SELECT CAST(enabled AS TEXT) FROM trigger_rules"),
            "0"
        );

        // Listing one is what turns it back on.
        update_trigger_rule(
            file.path(),
            "tg",
            "old",
            br#"{"name":"Old","agent_slug":"a","enabled":true,"filter_chat_ids":["42"]}"#,
        )
        .expect("update");
        assert_eq!(
            stored(&file, "SELECT CAST(enabled AS TEXT) FROM trigger_rules"),
            "1"
        );
    }

    /// The chat requirement is Telegram's. A Slack rule's list is a channel
    /// selection, and one with none is the workspace-wide default.
    #[test]
    fn a_slack_rule_may_still_list_no_channel() {
        let file = migrated();
        seed_integration_of(&file, "sl", "slack");
        for body in [
            &br#"{"agent_slug":"a","enabled":true,"filter_user_ids":["U0123ABCD"]}"#[..],
            br#"{"agent_slug":"a","enabled":true,"filter_user_ids":["U0123ABCD"],"filter_chat_ids":[]}"#,
            br#"{"agent_slug":"a","enabled":true,"filter_user_ids":["U0123ABCD"],"filter_chat_ids":["C0123ABCD"]}"#,
        ] {
            let created = create_trigger_rule(file.path(), "sl", body).expect("create");
            assert_eq!(created.status, axum::http::StatusCode::CREATED);
        }
    }

    /// #688: a Slack rule that is on must list a user. Both writes refuse it on
    /// the field, whatever shape "lists nobody" takes, and store nothing.
    #[test]
    fn a_slack_rule_cannot_be_enabled_without_an_allowed_user() {
        let file = migrated();
        seed_integration_of(&file, "sl", "slack");
        create_trigger_rule(
            file.path(),
            "sl",
            br#"{"agent_slug":"a","enabled":true,"filter_user_ids":["U0123ABCD"]}"#,
        )
        .expect("create");
        let id = stored(&file, "SELECT id FROM trigger_rules");

        let required = "at least one user id is required to enable: \
                        a Slack rule answers only the users it lists";
        for (body, want) in [
            (r#"{"agent_slug":"a","enabled":true}"#, required.to_string()),
            (
                r#"{"agent_slug":"a","enabled":true,"filter_user_ids":null}"#,
                required.to_string(),
            ),
            (
                r#"{"agent_slug":"a","enabled":true,"filter_user_ids":[]}"#,
                required.to_string(),
            ),
            (
                r#"{"agent_slug":"a","enabled":true,"filter_user_ids":[null,""," "]}"#,
                required.to_string(),
            ),
            // Not spelled like a user id: refused on or off, since it would be
            // stored and never match.
            (
                r#"{"agent_slug":"a","enabled":true,"filter_user_ids":["u0123abcd"]}"#,
                r#"user id "u0123abcd" is not a Slack user id"#.to_string(),
            ),
            (
                r#"{"agent_slug":"a","enabled":false,"filter_user_ids":["U0123ABCD","@ada"]}"#,
                r#"user id "@ada" is not a Slack user id"#.to_string(),
            ),
            (
                r#"{"agent_slug":"a","filter_user_ids":["C0123ABCD"]}"#,
                r#"user id "C0123ABCD" is not a Slack user id"#.to_string(),
            ),
            (
                r#"{"agent_slug":"a","filter_user_ids":["U"]}"#,
                r#"user id "U" is not a Slack user id"#.to_string(),
            ),
        ] {
            for err in [
                create_trigger_rule(file.path(), "sl", body.as_bytes()).expect_err("create"),
                update_trigger_rule(file.path(), "sl", &id, body.as_bytes()).expect_err("update"),
            ] {
                assert_eq!(
                    err.status(),
                    axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                    "{body}"
                );
                assert_eq!(
                    err.message(),
                    format!(r#"validation error for "filter_user_ids": {want}"#),
                    "{body}"
                );
            }
        }
        assert_eq!(
            stored(
                &file,
                "SELECT CAST(COUNT(*) AS TEXT) || '/' || MAX(filter_user_ids) FROM trigger_rules"
            ),
            r#"1/["U0123ABCD"]"#,
            "nothing was created and the stored list was not replaced"
        );
    }

    /// #688: a Slack rule that is off may be stored with no users, which is how
    /// a rule from before migration 53 is edited. The stored list is the given
    /// one trimmed, without blanks or repeats, and it ships after
    /// `filter_chat_ids`; an omitted key stores `[]`, not `null`.
    #[test]
    fn a_slack_rules_users_are_stored_normalised_and_an_off_rule_needs_none() {
        let file = migrated();
        seed_integration_of(&file, "sl", "slack");

        let off = create_trigger_rule(file.path(), "sl", br#"{"agent_slug":"a","enabled":false}"#)
            .expect("an off rule needs no users");
        assert!(
            body_of(&off)
                .contains(r#""enabled":false,"filter_prefix":"","filter_keywords":null,"filter_chat_ids":null,"filter_user_ids":[],"model":"#),
            "{}",
            body_of(&off)
        );
        let id = stored(&file, "SELECT id FROM trigger_rules");
        assert_eq!(
            stored(&file, "SELECT filter_user_ids FROM trigger_rules"),
            "[]"
        );

        let on = update_trigger_rule(
            file.path(),
            "sl",
            &id,
            br#"{"agent_slug":"a","enabled":true,
                 "filter_user_ids":[" U0123ABCD ","",null,"W9ENTERPRISE","U0123ABCD"]}"#,
        )
        .expect("enable with users");
        let wire =
            r#""filter_chat_ids":null,"filter_user_ids":["U0123ABCD","W9ENTERPRISE"],"model":"#;
        assert!(body_of(&on).contains(wire), "{}", body_of(&on));
        assert_eq!(
            stored(&file, "SELECT filter_user_ids FROM trigger_rules"),
            r#"["U0123ABCD","W9ENTERPRISE"]"#
        );
        let listed = list_trigger_rules(file.path(), "sl").expect("list");
        assert_eq!(
            listed[0].filter_user_ids,
            Some(vec!["U0123ABCD".to_string(), "W9ENTERPRISE".to_string()])
        );

        // Replace, like every other field: turning it off without the key
        // clears the list.
        update_trigger_rule(file.path(), "sl", &id, br#"{"agent_slug":"a"}"#).expect("off");
        assert_eq!(
            stored(&file, "SELECT filter_user_ids FROM trigger_rules"),
            "[]"
        );
    }

    /// #688: the user list is Slack's requirement. A Telegram rule stores
    /// whatever it is given there, unchecked, and is never asked for one.
    #[test]
    fn a_telegram_rule_stores_a_user_list_and_never_needs_one() {
        let file = migrated();
        seed_integration_of(&file, "tg", "telegram");
        let created = create_trigger_rule(
            file.path(),
            "tg",
            br#"{"agent_slug":"a","enabled":true,"filter_chat_ids":["42"]}"#,
        )
        .expect("no user list");
        assert!(
            body_of(&created).contains(r#""filter_chat_ids":["42"],"filter_user_ids":[],"#),
            "{}",
            body_of(&created)
        );
        let id = stored(&file, "SELECT id FROM trigger_rules");
        update_trigger_rule(
            file.path(),
            "tg",
            &id,
            br#"{"agent_slug":"a","enabled":true,"filter_chat_ids":["42"],
                 "filter_user_ids":["not a slack id"]}"#,
        )
        .expect("stored, not validated");
        assert_eq!(
            stored(&file, "SELECT filter_user_ids FROM trigger_rules"),
            r#"["not a slack id"]"#
        );
    }

    /// #688: a Slack rule from before migration 53 is on with no users. The
    /// row's enabled switch posts the stored rule back, and that is refused
    /// until a user is listed; turning it off, or editing it while off, works.
    #[test]
    fn a_slack_rule_predating_the_user_list_reads_back_empty_and_cannot_be_re_enabled() {
        let file = migrated();
        seed_integration_of(&file, "sl", "slack");
        Connection::open(file.path())
            .expect("open")
            .execute(
                "INSERT INTO trigger_rules
                    (id, integration_id, name, agent_slug, enabled, created_at, updated_at)
                 VALUES ('old', 'sl', 'Old', 'a', 1,
                         '2026-01-01 00:00:00 +0000 UTC', '2026-01-01 00:00:00 +0000 UTC')",
                [],
            )
            .expect("a rule written by an older build");
        let listed = list_trigger_rules(file.path(), "sl").expect("list");
        assert!(listed[0].enabled, "the migration left it on");
        assert_eq!(listed[0].filter_user_ids, Some(vec![]));

        let err = update_trigger_rule(
            file.path(),
            "sl",
            "old",
            br#"{"name":"Old","agent_slug":"a","enabled":true,"filter_user_ids":[]}"#,
        )
        .expect_err("posting it back as it is");
        assert_eq!(err.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        update_trigger_rule(
            file.path(),
            "sl",
            "old",
            br#"{"name":"Old","agent_slug":"a","enabled":false,"filter_user_ids":[]}"#,
        )
        .expect("turning it off");
    }

    #[test]
    fn a_trigger_rule_round_trips_through_create_update_and_delete() {
        let file = migrated();
        seed_integration(&file, "int-1");

        let created = create_trigger_rule(
            file.path(),
            "int-1",
            br#"{"name":"R","agent_slug":"a","enabled":true,"filter_keywords":["x"],
                 "filter_user_ids":["U0123ABCD"]}"#,
        )
        .expect("create rule");
        assert_eq!(created.status, axum::http::StatusCode::CREATED);
        let body = body_of(&created);
        assert!(body.contains(r#""agent_slug":"a""#), "{body}");
        assert!(body.contains(r#""filter_keywords":["x"]"#), "{body}");
        // A `TriggerRule` is a struct in Go, so this order is declaration order.
        assert!(body.starts_with(r#"{"id":"#), "{body}");
        // #681: a rule created after migration 48 is unlinked and does not
        // continue on a reply — the backfill was for the rules that existed.
        assert!(
            body.contains(
                r#""timeout_minutes":0,"task_id":"","continue_on_reply":false,"created_at":"#
            ),
            "{body}"
        );

        let id = stored(&file, "SELECT id FROM trigger_rules");

        // The link and the flag are written, and read back by the list.
        let conn = rusqlite::Connection::open(file.path()).expect("open");
        conn.execute(
            "INSERT INTO scheduled_tasks (id, name, prompt) VALUES ('task-1', 'T', 'p')",
            [],
        )
        .expect("seed task");
        drop(conn);
        let linked = update_trigger_rule(
            file.path(),
            "int-1",
            &id,
            br#"{"agent_slug":"a","task_id":"task-1","continue_on_reply":true}"#,
        )
        .expect("link rule");
        let wire =
            r#""timeout_minutes":0,"task_id":"task-1","continue_on_reply":true,"created_at":"#;
        assert!(body_of(&linked).contains(wire), "{}", body_of(&linked));
        let listed = list_trigger_rules(file.path(), "int-1").expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].task_id, "task-1");
        assert!(listed[0].continue_on_reply);

        // An omitted field is cleared, not preserved — `UpdateRule` replaces.
        let updated = update_trigger_rule(file.path(), "int-1", &id, br#"{"agent_slug":"b"}"#)
            .expect("update rule");
        assert_eq!(updated.status, axum::http::StatusCode::OK);
        let body = body_of(&updated);
        assert!(body.contains(r#""agent_slug":"b""#), "{body}");
        assert!(
            body.contains(r#""name":"""#),
            "an omitted name is cleared: {body}"
        );
        // A nil Go slice is `null`; an omitted keyword list is nil, not `[]`.
        assert!(body.contains(r#""filter_keywords":null"#), "{body}");
        // …and so are the link and the flag: replace, like every other field.
        assert!(
            body.contains(r#""task_id":"","continue_on_reply":false,"#),
            "{body}"
        );
        assert_eq!(
            stored(
                &file,
                "SELECT task_id || '/' || continue_on_reply FROM trigger_rules"
            ),
            "/0"
        );

        let deleted = delete_trigger_rule(file.path(), "int-1", &id).expect("delete rule");
        assert_eq!(deleted.status, axum::http::StatusCode::NO_CONTENT);
        assert!(deleted.body.is_none(), "a 204 carries no body at all");
    }

    /// Migration 39's five execution settings, end to end through the write
    /// path (#563).
    ///
    /// **The second half is the assertion that matters.** The `PUT` is replace,
    /// not preserve, so a body naming none of the five must clear all five — a
    /// test that only round-tripped them would pass just as well against a
    /// handler that quietly kept the stored values, which is the shape #540 had
    /// to undo on `TaskRequest`.
    #[test]
    fn a_rules_execution_settings_round_trip_and_an_omitted_one_is_cleared() {
        let file = migrated();
        seed_integration(&file, "int-1");

        let created = create_trigger_rule(
            file.path(),
            "int-1",
            br#"{"agent_slug":"a","model":"claude-opus-4-6","working_directory":"/srv/work",
                 "settings_profile_id":"p-7","permission_mode":"plan","timeout_minutes":45}"#,
        )
        .expect("create rule");
        assert_eq!(created.status, axum::http::StatusCode::CREATED);
        let body = body_of(&created);
        // A `TriggerRule` is a Go struct, so declaration order **is** key order:
        // asserting the run of five as one substring pins their position between
        // the filters and the timestamps, not merely their presence.
        assert!(
            body.contains(
                r#""filter_chat_ids":null,"filter_user_ids":[],"model":"claude-opus-4-6","working_directory":"/srv/work","settings_profile_id":"p-7","permission_mode":"plan","timeout_minutes":45,"task_id":"","continue_on_reply":false,"created_at":"#
            ),
            "{body}"
        );

        // They are read back from the column, not echoed from the request.
        let listed = list_trigger_rules(file.path(), "int-1").expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].model, "claude-opus-4-6");
        assert_eq!(listed[0].working_directory, "/srv/work");
        assert_eq!(listed[0].settings_profile_id, "p-7");
        assert_eq!(listed[0].permission_mode, "plan");
        assert_eq!(listed[0].timeout_minutes, 45);

        let id = stored(&file, "SELECT id FROM trigger_rules");
        let updated = update_trigger_rule(file.path(), "int-1", &id, br#"{"agent_slug":"a"}"#)
            .expect("update rule");
        let body = body_of(&updated);
        for cleared in [
            r#""model":"""#,
            r#""working_directory":"""#,
            r#""settings_profile_id":"""#,
            r#""permission_mode":"""#,
            r#""timeout_minutes":0"#,
        ] {
            assert!(body.contains(cleared), "not cleared: {cleared} in {body}");
        }
        let listed = list_trigger_rules(file.path(), "int-1").expect("list");
        assert_eq!(listed[0].timeout_minutes, 0);
        assert!(listed[0].model.is_empty());
    }

    /// A rule written before migration 39 reads back with all five at their
    /// zero value and nothing else about it moved.
    ///
    /// `fixture()` seeds `trigger_rules` through the hand-written test schema
    /// and names none of the five, which is exactly the row an existing Telegram
    /// install holds after the migration applies its `NOT NULL DEFAULT`s.
    #[test]
    fn a_rule_predating_the_execution_settings_reads_back_empty() {
        let file = fixture();
        let rules = list_trigger_rules(file.path(), "zulu-int").expect("rules");
        assert_eq!(rules.len(), 2);
        for rule in &rules {
            assert!(rule.model.is_empty(), "{rule:?}");
            assert!(rule.working_directory.is_empty(), "{rule:?}");
            assert!(rule.settings_profile_id.is_empty(), "{rule:?}");
            assert!(rule.permission_mode.is_empty(), "{rule:?}");
            assert_eq!(rule.timeout_minutes, 0, "{rule:?}");
        }
        // The fields the Telegram half already depended on are untouched.
        assert_eq!(rules[0].id, "r1");
        assert_eq!(rules[0].filter_keywords, Some(vec!["a".into(), "b".into()]));
    }

    /// The two constrained settings, each a 422 that names its own field.
    ///
    /// Both `create` and `update` are exercised, because the check is one
    /// function called from two handlers and deleting either call site is
    /// invisible to a test that only drives one of them. The assertion is the
    /// whole `validation error for "<field>"` prefix rather than the field name
    /// alone: the message repeats the field, so a bare `contains` passes with
    /// the wrong field hardcoded.
    #[test]
    fn an_unknown_permission_mode_or_an_out_of_range_timeout_is_422() {
        let file = migrated();
        seed_integration(&file, "int-1");
        create_trigger_rule(file.path(), "int-1", br#"{"agent_slug":"a"}"#).expect("seed rule");
        let id = stored(&file, "SELECT id FROM trigger_rules");

        for (body, field) in [
            (
                &br#"{"agent_slug":"a","permission_mode":"yolo"}"#[..],
                "permission_mode",
            ),
            (
                &br#"{"agent_slug":"a","timeout_minutes":300}"#[..],
                "timeout_minutes",
            ),
            (
                &br#"{"agent_slug":"a","timeout_minutes":-1}"#[..],
                "timeout_minutes",
            ),
        ] {
            for err in [
                create_trigger_rule(file.path(), "int-1", body).expect_err("create"),
                update_trigger_rule(file.path(), "int-1", &id, body).expect_err("update"),
            ] {
                assert_eq!(
                    err.status(),
                    axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                    "{field}"
                );
                assert!(
                    err.message()
                        .starts_with(&format!(r#"validation error for "{field}""#)),
                    "{}",
                    err.message()
                );
            }
        }
    }

    /// #681: `task_id` has no foreign key, so the write is what refuses an id
    /// that names no task — on both routes, and before anything is stored.
    #[test]
    fn a_rule_linked_to_a_task_that_does_not_exist_is_422() {
        let file = migrated();
        seed_integration(&file, "int-1");
        create_trigger_rule(file.path(), "int-1", br#"{"agent_slug":"a"}"#).expect("seed rule");
        let id = stored(&file, "SELECT id FROM trigger_rules");

        let body = &br#"{"agent_slug":"b","task_id":"no-such-task"}"#[..];
        for err in [
            create_trigger_rule(file.path(), "int-1", body).expect_err("create"),
            update_trigger_rule(file.path(), "int-1", &id, body).expect_err("update"),
        ] {
            assert_eq!(err.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);
            assert!(
                err.message()
                    .starts_with(r#"validation error for "task_id""#),
                "{}",
                err.message()
            );
        }
        assert_eq!(
            stored(
                &file,
                "SELECT COUNT(*) || '/' || MAX(agent_slug) FROM trigger_rules"
            ),
            "1/a",
            "neither refusal wrote anything"
        );
    }

    /// #693: a task an external trigger starts runs read-only unless it says
    /// otherwise. Linking a rule — on create, and on an update whether or not
    /// the link changed — gives a task with no mode `read_only`, and leaves a
    /// task that states one alone.
    #[test]
    fn linking_a_rule_gives_a_task_with_no_mode_read_only() {
        let file = migrated();
        seed_integration(&file, "int-1");
        Connection::open(file.path())
            .expect("open")
            .execute_batch(
                "INSERT INTO scheduled_tasks (id, name, prompt, permission_mode) VALUES
                     ('bare', 'T', 'p', ''), ('wide', 'T', 'p', 'full'),
                     ('later', 'T', 'p', '');",
            )
            .expect("seed tasks");
        let mode = |id: &str| {
            stored(
                &file,
                &format!("SELECT permission_mode FROM scheduled_tasks WHERE id = '{id}'"),
            )
        };

        let body = |task: &str| {
            format!(
                r#"{{"agent_slug":"a","enabled":true,"task_id":"{task}","filter_user_ids":["U0123ABCD"]}}"#
            )
        };
        create_trigger_rule(file.path(), "int-1", body("bare").as_bytes()).expect("create");
        create_trigger_rule(file.path(), "int-1", body("wide").as_bytes()).expect("create");
        assert_eq!(mode("bare"), "read_only");
        assert_eq!(mode("wide"), "full", "a stated mode is the user's choice");

        // An update that keeps its link still asks: the task lost its mode
        // after the rule was linked.
        let id = stored(&file, "SELECT id FROM trigger_rules WHERE task_id = 'bare'");
        Connection::open(file.path())
            .expect("open")
            .execute(
                "UPDATE scheduled_tasks SET permission_mode = '' WHERE id = 'bare'",
                [],
            )
            .expect("hand-edit");
        update_trigger_rule(file.path(), "int-1", &id, body("bare").as_bytes()).expect("update");
        assert_eq!(mode("bare"), "read_only");
        update_trigger_rule(file.path(), "int-1", &id, body("later").as_bytes()).expect("relink");
        assert_eq!(mode("later"), "read_only");
    }

    /// #687: nothing clears `task_id` when its task is deleted, so the update
    /// accepts the stored id back — a save that leaves the link alone and the
    /// row's enabled switch both send it — and still refuses a *new* unknown one.
    #[test]
    fn a_rule_whose_task_was_deleted_can_still_be_updated() {
        let file = migrated();
        seed_integration(&file, "int-1");
        Connection::open(file.path())
            .expect("open")
            .execute(
                "INSERT INTO scheduled_tasks (id, name, prompt) VALUES ('task-1', 'T', 'p')",
                [],
            )
            .expect("seed task");
        create_trigger_rule(
            file.path(),
            "int-1",
            br#"{"agent_slug":"a","enabled":true,"task_id":"task-1","filter_user_ids":["U0123ABCD"]}"#,
        )
        .expect("linked rule");
        let id = stored(&file, "SELECT id FROM trigger_rules");
        Connection::open(file.path())
            .expect("open")
            .execute("DELETE FROM scheduled_tasks WHERE id = 'task-1'", [])
            .expect("delete task");

        let answer = update_trigger_rule(
            file.path(),
            "int-1",
            &id,
            br#"{"agent_slug":"b","enabled":false,"task_id":"task-1"}"#,
        )
        .unwrap_or_else(|e| panic!("the stored id is accepted back: {}", e.message()));
        assert_eq!(answer.status, axum::http::StatusCode::OK);
        assert_eq!(
            stored(
                &file,
                "SELECT agent_slug || '/' || enabled || '/' || task_id FROM trigger_rules"
            ),
            "b/0/task-1",
            "the write landed and kept the link"
        );

        let err = update_trigger_rule(
            file.path(),
            "int-1",
            &id,
            br#"{"agent_slug":"c","task_id":"another-missing-task"}"#,
        )
        .expect_err("a different unknown id");
        assert_eq!(err.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            err.message()
                .starts_with(r#"validation error for "task_id""#),
            "{}",
            err.message()
        );
        assert_eq!(
            stored(&file, "SELECT agent_slug FROM trigger_rules"),
            "b",
            "the refusal wrote nothing"
        );
    }

    /// The accepted side of the same two rules, derived from the constants
    /// rather than transcribed — a mode added to
    /// [`super::super::chats::CHAT_PERMISSION_MODES`] and not reachable through
    /// this validator would fail here.
    #[test]
    fn every_declared_permission_mode_and_both_timeout_bounds_are_accepted() {
        let file = migrated();
        seed_integration(&file, "int-1");
        Connection::open(file.path())
            .expect("open")
            .execute(
                "INSERT INTO scheduled_tasks (id, name, prompt, permission_mode)
                 VALUES ('task-1', 'T', 'p', 'full')",
                [],
            )
            .expect("seed task");

        for mode in super::super::chats::CHAT_PERMISSION_MODES {
            // #791: `bypass` requires a linked task; every other mode is valid
            // on an unlinked rule too.
            let task = if mode == "bypass" {
                r#","task_id":"task-1""#
            } else {
                ""
            };
            let body = format!(r#"{{"agent_slug":"a","permission_mode":"{mode}"{task}}}"#);
            create_trigger_rule(file.path(), "int-1", body.as_bytes())
                .unwrap_or_else(|e| panic!("permission_mode {mode:?}: {}", e.message()));
        }
        // The range is inclusive at both ends.
        for minutes in [0, RULE_MAX_TIMEOUT_MINUTES] {
            let body = format!(r#"{{"agent_slug":"a","timeout_minutes":{minutes}}}"#);
            create_trigger_rule(file.path(), "int-1", body.as_bytes())
                .unwrap_or_else(|e| panic!("timeout_minutes {minutes}: {}", e.message()));
        }
    }

    /// #791: an unlinked rule's own run passes `PermissionGate::NotFull`
    /// (#694), so `bypass` can only fail. Both writes refuse it with a 422 on
    /// `permission_mode` — whether the rule would be on or off — and write
    /// nothing. An existing unlinked rule cannot be changed to `bypass` either.
    #[test]
    fn an_unlinked_rule_with_bypass_is_422_on_create_and_update() {
        const REFUSED: &str = r#"validation error for "permission_mode": bypass requires a linked task: an unlinked rule always runs with permission checks on"#;
        let file = migrated();
        seed_integration(&file, "int-1");

        let bodies: [&[u8]; 2] = [
            br#"{"agent_slug":"a","permission_mode":"bypass"}"#,
            br#"{"agent_slug":"a","enabled":true,"permission_mode":"bypass",
                 "filter_user_ids":["U0123ABCD"]}"#,
        ];
        for body in bodies {
            let err = create_trigger_rule(file.path(), "int-1", body).expect_err("create");
            assert_eq!(err.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(err.message(), REFUSED);
        }
        assert_eq!(
            stored(&file, "SELECT CAST(COUNT(*) AS TEXT) FROM trigger_rules"),
            "0",
            "neither refusal wrote a rule"
        );

        create_trigger_rule(
            file.path(),
            "int-1",
            br#"{"agent_slug":"a","enabled":false}"#,
        )
        .expect("a valid unlinked rule");
        let id = stored(&file, "SELECT id FROM trigger_rules");
        for body in bodies {
            let err = update_trigger_rule(file.path(), "int-1", &id, body).expect_err("update");
            assert_eq!(err.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(err.message(), REFUSED);
        }
        assert_eq!(
            stored(
                &file,
                "SELECT agent_slug || '/' || permission_mode || '/' || task_id FROM trigger_rules"
            ),
            "a//",
            "the refusals wrote nothing"
        );
    }

    /// #791: `bypass` stays valid on a rule linked to a task — its own mode is
    /// unused while the task runs — and unlinking it is refused until the
    /// mode is changed to one an unlinked rule can run.
    #[test]
    fn a_linked_rule_may_be_bypass_and_unlinking_it_unchanged_is_422() {
        let file = migrated();
        seed_integration(&file, "int-1");
        Connection::open(file.path())
            .expect("open")
            .execute(
                "INSERT INTO scheduled_tasks (id, name, prompt, permission_mode)
                 VALUES ('task-full', 'T', 'p', 'full')",
                [],
            )
            .expect("seed task");

        let linked = br#"{"agent_slug":"a","enabled":true,"permission_mode":"bypass",
                          "task_id":"task-full","filter_user_ids":["U0123ABCD"]}"#;
        create_trigger_rule(file.path(), "int-1", linked).expect("a linked rule may be bypass");
        let id = stored(&file, "SELECT id FROM trigger_rules");
        assert_eq!(
            stored(
                &file,
                "SELECT permission_mode || '/' || task_id FROM trigger_rules"
            ),
            "bypass/task-full"
        );
        update_trigger_rule(file.path(), "int-1", &id, linked)
            .expect("an update that keeps the link and bypass");

        let unlinked = br#"{"agent_slug":"a","enabled":true,"permission_mode":"bypass",
                            "task_id":"","filter_user_ids":["U0123ABCD"]}"#;
        let err = update_trigger_rule(file.path(), "int-1", &id, unlinked).expect_err("unlink");
        assert_eq!(err.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            err.message()
                .starts_with(r#"validation error for "permission_mode""#),
            "{}",
            err.message()
        );
        assert_eq!(
            stored(
                &file,
                "SELECT permission_mode || '/' || task_id FROM trigger_rules"
            ),
            "bypass/task-full",
            "the refusal kept the old link and mode"
        );

        update_trigger_rule(
            file.path(),
            "int-1",
            &id,
            br#"{"agent_slug":"a","enabled":true,"permission_mode":"default",
                 "filter_user_ids":["U0123ABCD"]}"#,
        )
        .expect("unlinking after changing the mode");
        assert_eq!(
            stored(
                &file,
                "SELECT permission_mode || '/' || task_id FROM trigger_rules"
            ),
            "default/"
        );
    }

    /// #791: a rule stored as an unlinked `bypass` before this check existed is
    /// data, not silently migrated. Reads keep returning it; a write that
    /// leaves the state alone — including the row's enabled switch — is
    /// refused, and changing the mode or linking a task saves normally.
    #[test]
    fn a_stored_unlinked_bypass_rule_is_preserved_and_can_be_fixed() {
        let file = migrated();
        seed_integration(&file, "int-1");
        Connection::open(file.path())
            .expect("open")
            .execute(
                "INSERT INTO trigger_rules
                    (id, integration_id, name, agent_slug, enabled, permission_mode,
                     filter_user_ids, created_at, updated_at)
                 VALUES ('old', 'int-1', 'Old', 'a', 1, 'bypass',
                         '[\"U0123ABCD\"]',
                         '2026-01-01 00:00:00 +0000 UTC', '2026-01-01 00:00:00 +0000 UTC')",
                [],
            )
            .expect("a row written before #791");

        let listed = list_trigger_rules(file.path(), "int-1").expect("list");
        assert_eq!(listed[0].permission_mode, "bypass");
        assert_eq!(listed[0].task_id, "");
        assert!(listed[0].enabled);

        // The row's enabled switch posts the stored rule back verbatim.
        let err = update_trigger_rule(
            file.path(),
            "int-1",
            "old",
            br#"{"name":"Old","agent_slug":"a","enabled":false,"permission_mode":"bypass",
                 "filter_user_ids":["U0123ABCD"]}"#,
        )
        .expect_err("posting the stored bypass rule back");
        assert_eq!(err.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            err.message()
                .starts_with(r#"validation error for "permission_mode""#),
            "{}",
            err.message()
        );
        assert_eq!(
            stored(
                &file,
                "SELECT permission_mode || '/' || enabled FROM trigger_rules"
            ),
            "bypass/1",
            "the stored row was not silently rewritten"
        );

        update_trigger_rule(
            file.path(),
            "int-1",
            "old",
            br#"{"name":"Old","agent_slug":"a","enabled":false,"permission_mode":"default",
                 "filter_user_ids":["U0123ABCD"]}"#,
        )
        .expect("fixing the mode");
        assert_eq!(
            stored(&file, "SELECT permission_mode FROM trigger_rules"),
            "default"
        );
    }

    /// The ownership check runs before the body is decoded, so a malformed
    /// payload aimed at another integration's rule is 403 and not 400.
    #[test]
    fn a_rule_owned_by_another_integration_is_403_before_the_body_is_read() {
        let file = migrated();
        seed_integration(&file, "int-1");
        seed_integration(&file, "int-2");
        let created =
            create_trigger_rule(file.path(), "int-1", br#"{"agent_slug":"a"}"#).expect("create");
        assert_eq!(created.status, axum::http::StatusCode::CREATED);
        let id = stored(&file, "SELECT id FROM trigger_rules");

        for body in [&br#"{"agent_slug":"b"}"#[..], b"not json at all"] {
            let err = update_trigger_rule(file.path(), "int-2", &id, body)
                .expect_err("wrong integration");
            assert_eq!(
                err.status(),
                axum::http::StatusCode::FORBIDDEN,
                "body: {body:?}"
            );
            assert_eq!(err.message(), "rule does not belong to this integration");
        }

        let err = delete_trigger_rule(file.path(), "int-2", &id).expect_err("wrong integration");
        assert_eq!(err.status(), axum::http::StatusCode::FORBIDDEN);
    }

    #[test]
    fn a_missing_rule_is_404_and_a_missing_integration_is_too() {
        let file = migrated();
        let err = update_trigger_rule(file.path(), "int-1", "nope", br#"{"agent_slug":"a"}"#)
            .expect_err("missing rule");
        assert_eq!(err.status(), axum::http::StatusCode::NOT_FOUND);
        assert_eq!(err.message(), r#"trigger_rule "nope" not found"#);

        let err = create_trigger_rule(file.path(), "ghost", br#"{"agent_slug":"a"}"#)
            .expect_err("missing integration");
        assert_eq!(err.status(), axum::http::StatusCode::NOT_FOUND);
        assert_eq!(err.message(), r#"integration "ghost" not found"#);
    }

    #[test]
    fn a_rule_without_an_agent_slug_is_422() {
        let file = migrated();
        seed_integration(&file, "int-1");
        let err = create_trigger_rule(file.path(), "int-1", br#"{"name":"R"}"#)
            .expect_err("no agent_slug");
        assert_eq!(err.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            err.message().contains("agent_slug is required"),
            "{}",
            err.message()
        );
    }

    /// #335: the integration and trigger-rule writes' own lines.
    ///
    /// `integration created … name=` is the one line here that carries
    /// user-authored text the access line does not, and it is deliberate — a
    /// line that cannot say which integration was created is most of what it is
    /// for. See `writes::service_log_convention`.
    #[test]
    fn the_integration_writes_log_their_entity_and_outcome() {
        crate::native::writes::testlog::install();
        let file = migrated();

        create(
            file.path(),
            br#"{"name":"Logged Bot","type":"telegram","credentials":{"bot_token":"t"}}"#,
        )
        .expect("create");
        let created = crate::native::writes::testlog::matching(r#"name="Logged Bot""#);
        assert_eq!(created.len(), 1, "{created:?}");
        assert!(
            created[0].starts_with("INFO integration created id=\""),
            "{}",
            created[0]
        );

        seed_full_integration(&file, "logged-int", None);
        update(
            file.path(),
            "logged-int",
            br#"{"name":"N","type":"github"}"#,
        )
        .expect("update");
        crate::native::writes::testlog::assert_info_once(r#"integration updated id="logged-int""#);

        delete(file.path(), "logged-int").expect("delete");
        crate::native::writes::testlog::assert_info_once(r#"integration deleted id="logged-int""#);
    }

    /// The trigger-rule half, whose create line carries both ids as Go's does.
    #[test]
    fn the_trigger_rule_writes_log_their_entity_and_outcome() {
        crate::native::writes::testlog::install();
        let file = migrated();
        seed_integration(&file, "rule-int");

        create_trigger_rule(file.path(), "rule-int", br#"{"agent_slug":"a"}"#).expect("create");
        let id = stored(&file, "SELECT id FROM trigger_rules");
        crate::native::writes::testlog::assert_info_once(&format!(
            r#"trigger rule created id="{id}" integration_id="rule-int""#
        ));

        update_trigger_rule(file.path(), "rule-int", &id, br#"{"agent_slug":"b"}"#)
            .expect("update");
        crate::native::writes::testlog::assert_info_once(&format!(
            r#"trigger rule updated id="{id}""#
        ));

        delete_trigger_rule(file.path(), "rule-int", &id).expect("delete");
        crate::native::writes::testlog::assert_info_once(&format!(
            r#"trigger rule deleted id="{id}""#
        ));
    }
}

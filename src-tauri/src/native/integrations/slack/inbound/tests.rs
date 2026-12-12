//! The `app_mention` handler, end to end (#568).
//!
//! **These live in the library, not in `src-tauri/tests/`, and they have to.**
//! Every assertion here is about a request Agento *sends to Slack* — the
//! threaded reply, its `thread_ts`, the permalink — and the seam that points a
//! Slack request at a fake is `client::API_BASE`, which is `#[cfg(test)]` on
//! this crate precisely so it cannot exist in a shipped binary. An
//! integration-test crate cannot reach it. `trigger/dispatcher.rs` records the
//! same constraint at the same wall, which is why `tests/trigger_run.rs` stops
//! one function short of Telegram's reply.
//!
//! So this file is `tests/slack_socket.rs`'s fake-server half and
//! `tests/headless_resume.rs`'s fake-CLI half, in one place: an axum fake Slack
//! that records every call, and a Python CLI that records its argv, refuses to
//! overlap with itself and answers a different sentence each time it is
//! spawned.
//!
//! Two process-global seams are taken in a fixed order everywhere below —
//! `api_base_lock` and then the `AGENTO_CLAUDE_EXECUTABLE` lock — because other
//! suites in this binary take the first one alone.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::Uri;

use crate::native::agent_run::RunResult;
use crate::native::integrations::slack::client::{api_base_lock, set_api_base};
use crate::native::integrations::slack::socket::AppMention;

use crate::native::trigger::match_rule::RuleFilters;

use super::{Dropped, ERROR_REPLY, NO_RESPONSE_REPLY, filtered_prompt, reply_for, strip_mention};

const BOT_USER: &str = "U0BOT";
const CHANNEL: &str = "C1";
/// Who every fixture mention is from, and who every seeded rule lists (#688).
const SENDER: &str = "U1";

// ─── The fake Slack ──────────────────────────────────────────────────────────

/// One request the fake answered: which method, and the body it carried.
#[derive(Clone, Debug)]
struct Call {
    method: String,
    body: String,
}

#[derive(Clone, Default)]
struct FakeSlack {
    calls: Arc<Mutex<Vec<Call>>>,
    /// Cleared to make `auth.test` refuse, which is the one Slack failure the
    /// handler cannot work around: without the bot user id it can neither strip
    /// the mention nor apply the empty-remainder rule.
    auth_works: Arc<std::sync::atomic::AtomicBool>,
}

impl FakeSlack {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().expect("the fake's lock").clone()
    }

    /// The `text` of every `chat.postMessage`, in the order Slack received them.
    fn posted(&self) -> Vec<(String, String)> {
        self.calls()
            .iter()
            .filter(|call| call.method == "chat.postMessage")
            .map(|call| {
                let payload: serde_json::Value =
                    serde_json::from_str(&call.body).expect("a JSON post body");
                (
                    payload["thread_ts"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    payload["text"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    }
}

async fn serve(State(state): State<FakeSlack>, uri: Uri, body: String) -> axum::response::Response {
    let method = uri.path().trim_start_matches('/').to_string();
    state.calls.lock().expect("the fake's lock").push(Call {
        method: method.clone(),
        body,
    });
    let reply = match method.as_str() {
        "auth.test" if !state.auth_works.load(std::sync::atomic::Ordering::Relaxed) => {
            serde_json::json!({"ok": false, "error": "invalid_auth"})
        }
        "auth.test" => serde_json::json!({"ok": true, "user_id": BOT_USER, "team": "T"}),
        "conversations.info" => {
            serde_json::json!({"ok": true, "channel": {"id": CHANNEL, "name": "general"}})
        }
        "chat.getPermalink" => {
            serde_json::json!({"ok": true, "permalink": "https://slack.example/p/1"})
        }
        "chat.postMessage" => serde_json::json!({"ok": true, "ts": "1700000000.000200"}),
        _ => serde_json::json!({"ok": false, "error": "unknown_method"}),
    };
    axum::response::IntoResponse::into_response(axum::Json(reply))
}

/// Points every Slack request at a recording fake for as long as the guard lives.
async fn fake_slack() -> FakeSlack {
    let state = FakeSlack {
        calls: Arc::default(),
        auth_works: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    let app = axum::Router::new()
        .fallback(serve)
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the fake slack");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    set_api_base(Some(base));
    state
}

// ─── The fake CLI ────────────────────────────────────────────────────────────

/// `AGENTO_CLAUDE_EXECUTABLE` is process-wide, so the tests that set it are
/// serialized against each other.
fn env_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn python3() -> Option<String> {
    for candidate in ["python3", "python"] {
        if std::process::Command::new(candidate)
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
        {
            return Some(candidate.to_string());
        }
    }
    None
}

fn json_str(path: &Path) -> String {
    serde_json::to_string(&path.to_string_lossy()).expect("encode path")
}

fn argv_log(dir: &Path) -> PathBuf {
    dir.join("argv.jsonl")
}
/// Exists while a fake CLI is answering. Two at once is the bug.
fn busy_marker(dir: &Path) -> PathBuf {
    dir.join("busy")
}
/// Written if a fake CLI ever found [`busy_marker`] already there.
fn overlap_marker(dir: &Path) -> PathBuf {
    dir.join("overlap")
}

/// A CLI that records its argv, refuses to overlap with itself, holds for
/// `hold_ms`, and answers `answer` with `{n}` replaced by how many times it has
/// been asked.
///
/// It inherits `tests/scheduled_run.rs`'s trap deliberately — **no exit after
/// the result** — so a run that went through `claude::client::Session` rather
/// than the one-shot `query` hangs rather than passing, which is what the
/// deadline around every await below is for.
fn fake_cli(dir: &Path, answer: &str, session: &str, is_error: bool, hold_ms: u64) -> PathBuf {
    let script = format!(
        r#"#!/usr/bin/env {python}
import json, os, sys, time

with open({argv_log}, "a") as _argv:
    _argv.write(json.dumps({{"argv": sys.argv, "cwd": os.getcwd()}}) + "\n")
    _argv.flush()

ANSWER = {answer}
SESSION = {session}
IS_ERROR = {is_error}
HOLD = {hold}
BUSY = {busy}
OVERLAP = {overlap}
COUNTER = {counter}

def say(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def ack(request_id):
    say({{"type": "control_response",
         "response": {{"subtype": "success", "request_id": request_id,
                       "response": {{"models": [{{"value": "fake", "displayName": "Fake"}}],
                                     "account": {{"apiProvider": "fake"}},
                                     "output_style": "default"}}}}}})

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    req = msg.get("request") or {{}}
    if msg.get("type") == "control_request" and req.get("subtype") == "initialize":
        ack(req.get("request_id") or msg.get("request_id"))
        continue
    if msg.get("type") == "user":
        try:
            n = int(open(COUNTER).read()) + 1
        except Exception:
            n = 1
        open(COUNTER, "w").write(str(n))
        if os.path.exists(BUSY):
            open(OVERLAP, "w").close()
        open(BUSY, "w").close()
        time.sleep(HOLD / 1000.0)
        os.remove(BUSY)
        say({{"type": "result", "subtype": "success", "is_error": IS_ERROR,
             "result": ANSWER.replace("{{n}}", str(n)),
             "session_id": SESSION + "-" + str(n),
             "usage": {{"input_tokens": 1, "output_tokens": 2,
                       "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}}}})
        # Deliberately no exit; see the doc comment.
        continue
"#,
        python = python3().unwrap_or_else(|| "python3".into()),
        argv_log = json_str(&argv_log(dir)),
        answer = serde_json::to_string(answer).expect("encode answer"),
        session = serde_json::to_string(session).expect("encode session"),
        is_error = if is_error { "True" } else { "False" },
        hold = hold_ms,
        busy = json_str(&busy_marker(dir)),
        overlap = json_str(&overlap_marker(dir)),
        counter = json_str(&dir.join("counter")),
    );
    let path = dir.join("fake-claude");
    std::fs::write(&path, script).expect("write the fake CLI");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod the fake CLI");
    }
    path
}

/// Every `(argv, cwd)` the fake CLI was invoked with, in order.
///
/// The working directory has no command-line flag — it is `Command::current_dir`
/// — so the process reporting its own is the only way to see it.
fn spawns(dir: &Path) -> Vec<(Vec<String>, String)> {
    let Ok(raw) = std::fs::read_to_string(argv_log(dir)) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let entry: serde_json::Value = serde_json::from_str(line).expect("a spawn line");
            (
                serde_json::from_value(entry["argv"].clone()).expect("argv"),
                entry["cwd"].as_str().expect("cwd").to_string(),
            )
        })
        .collect()
}

fn flag<'a>(argv: &'a [String], name: &str) -> Option<&'a str> {
    let at = argv.iter().position(|arg| arg == name)?;
    argv.get(at + 1).map(String::as_str)
}

// ─── The database ────────────────────────────────────────────────────────────

/// One Slack integration, with inbound on, and no trigger rules yet.
fn migrated(dir: &Path, integration_id: &str) -> PathBuf {
    let db_path = dir.join("agento.db");
    let mut conn = rusqlite::Connection::open(&db_path).expect("open");
    crate::native::migrate::apply(&mut conn).expect("migrate");
    conn.execute(
        "INSERT INTO integrations
            (id, name, type, enabled, credentials, services, created_at, updated_at,
             inbound_enabled, inbound_status, inbound_error)
         VALUES (?1, 'Slack', 'slack', 1, '{\"bot_token\":\"xoxb-t\"}', '{}',
                 '2026-01-01 00:00:00 +0000 UTC', '2026-01-01 00:00:00 +0000 UTC', 1, '', '')",
        [integration_id],
    )
    .expect("seed the integration");
    db_path
}

/// A trigger rule with no message filters, oldest-first by `created_at`.
#[allow(clippy::too_many_arguments)] // one parameter per stored column, by design
fn seed_rule(
    db_path: &Path,
    integration_id: &str,
    id: &str,
    enabled: bool,
    channels: &str,
    model: &str,
    working_directory: &str,
    created_at: &str,
) {
    seed_filtered_rule(
        db_path,
        integration_id,
        id,
        enabled,
        channels,
        model,
        working_directory,
        created_at,
        "",
        "[]",
    );
}

/// The same, with `filter_prefix` and `filter_keywords` as they are stored — the
/// prefix bare, the keywords a JSON array (#582).
#[allow(clippy::too_many_arguments)] // one parameter per stored column, by design
fn seed_filtered_rule(
    db_path: &Path,
    integration_id: &str,
    id: &str,
    enabled: bool,
    channels: &str,
    model: &str,
    working_directory: &str,
    created_at: &str,
    prefix: &str,
    keywords: &str,
) {
    let conn = rusqlite::Connection::open(db_path).expect("open");
    conn.execute(
        "INSERT INTO trigger_rules
            (id, integration_id, name, agent_slug, enabled, filter_prefix, filter_keywords,
             filter_chat_ids, model, working_directory, settings_profile_id, permission_mode,
             timeout_minutes, created_at, updated_at, filter_user_ids)
         VALUES (?1, ?2, ?1, '', ?3, ?8, ?9, ?4, ?5, ?6, '', 'plan', 0, ?7, ?7, ?10)",
        rusqlite::params![
            id,
            integration_id,
            enabled,
            channels,
            model,
            working_directory,
            created_at,
            prefix,
            keywords,
            // Every seeded rule lists the fixture's sender (#688).
            format!(r#"["{SENDER}"]"#)
        ],
    )
    .expect("seed a rule");
}

fn messages(db_path: &Path, chat_id: &str) -> Vec<(String, String)> {
    let conn = rusqlite::Connection::open(db_path).expect("open");
    let mut stmt = conn
        .prepare("SELECT role, content FROM chat_messages WHERE session_id = ?1 ORDER BY id")
        .expect("prepare");
    let rows = stmt
        .query_map([chat_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query");
    rows.map(|row| row.expect("a row")).collect()
}

/// `(chat_id, permalink)` for every mapped thread.
fn threads(db_path: &Path) -> Vec<(String, String, String)> {
    let conn = rusqlite::Connection::open(db_path).expect("open");
    let mut stmt = conn
        .prepare("SELECT thread_ts, chat_id, permalink FROM inbound_threads ORDER BY rowid")
        .expect("prepare");
    let rows = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("query");
    rows.map(|row| row.expect("a row")).collect()
}

fn chat_title(db_path: &Path, chat_id: &str) -> String {
    let conn = rusqlite::Connection::open(db_path).expect("open");
    conn.query_row(
        "SELECT title FROM chat_sessions WHERE id = ?1",
        [chat_id],
        |row| row.get(0),
    )
    .expect("the chat exists")
}

// ─── Driving ─────────────────────────────────────────────────────────────────

fn mention(text: &str, ts: &str, thread_ts: &str, integration_id: &str) -> AppMention {
    AppMention {
        integration_id: integration_id.to_string(),
        channel: CHANNEL.to_string(),
        user: SENDER.to_string(),
        text: text.to_string(),
        ts: ts.to_string(),
        thread_ts: thread_ts.to_string(),
        event_id: format!("Ev{ts}"),
    }
}

/// The deadline every await below carries, naming the trap it catches.
async fn finish(future: impl std::future::Future<Output = ()>) {
    tokio::time::timeout(Duration::from_secs(45), future)
        .await
        .expect("the handler must finish, not hang: a `Session` here never sees stdout close");
}

/// Wait for `path` to appear, or give up. Never blocks the runtime thread: the
/// task it is waiting on is running on it.
async fn wait_for(path: &Path) {
    for _ in 0..2000 {
        if path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("{} never appeared", path.display());
}

// ─── The pure parts ──────────────────────────────────────────────────────────

/// The bot's own mention goes; everyone else's stays.
#[test]
fn only_the_bots_own_mention_is_stripped() {
    for (text, want) in [
        ("<@U0BOT> hello", "hello"),
        ("<@U0BOT|agento> hello", "hello"),
        ("hey <@U0BOT> what is up", "hey  what is up"),
        ("<@U0BOT>", ""),
        ("   <@U0BOT>   \n ", ""),
        // Somebody else, and somebody whose id merely starts the same way.
        ("<@U1> hello", "<@U1> hello"),
        ("<@U0BOTX> hello", "<@U0BOTX> hello"),
        ("<@U0BOT> tell <@U9> about it", "tell <@U9> about it"),
        // Nothing to strip is the text, trimmed.
        ("  plain  ", "plain"),
    ] {
        assert_eq!(strip_mention(text, BOT_USER), want, "stripping {text:?}");
    }
}

/// Only the filters, which is all [`filtered_prompt`] reads of a rule.
fn filters(prefix: &str, keywords: &[&str], channels: &[&str]) -> RuleFilters {
    RuleFilters {
        prefix: prefix.to_string(),
        keywords: keywords.iter().map(|k| k.to_string()).collect(),
        chat_ids: channels.iter().map(|c| c.to_string()).collect(),
        user_ids: Vec::new(),
    }
}

/// #582's first criterion: the prefix decides, and what follows it is the run.
#[test]
fn a_prefix_gates_the_mention_and_the_remainder_is_the_prompt() {
    let ask = filters("/ask", &[], &[]);
    assert_eq!(
        filtered_prompt(&ask, "<@U0BOT> /ask what is the status", BOT_USER, CHANNEL),
        Ok("what is the status".to_string())
    );
    assert_eq!(
        filtered_prompt(&ask, "<@U0BOT> what is the status", BOT_USER, CHANNEL),
        Err(Dropped::Filtered),
        "a mention that does not carry the prefix runs nothing"
    );
}

/// …and it decides on the *stripped* text, so where the `@mention` sits in the
/// message cannot change the answer. Slack puts it wherever the user typed it.
#[test]
fn the_prefix_is_matched_wherever_the_mention_was_typed() {
    let ask = filters("/ask", &[], &[]);
    for text in [
        "<@U0BOT> /ask deploy the thing",
        "/ask <@U0BOT> deploy the thing",
        "/ask deploy the thing <@U0BOT>",
        "<@U0BOT|agento> /ask deploy the thing",
    ] {
        assert_eq!(
            filtered_prompt(&ask, text, BOT_USER, CHANNEL),
            Ok("deploy the thing".to_string()),
            "matching {text:?}"
        );
    }
}

/// Keywords are a case-insensitive OR — and they read the stripped text, which
/// is the one place this path deliberately differs from Telegram's.
#[test]
fn keywords_are_case_insensitive_and_never_see_the_bots_own_id() {
    let deploy = filters("", &["deploy"], &[]);
    assert_eq!(
        filtered_prompt(&deploy, "<@U0BOT> please Deploy staging", BOT_USER, CHANNEL),
        Ok("please Deploy staging".to_string())
    );
    assert_eq!(
        filtered_prompt(&deploy, "<@U0BOT> please ship staging", BOT_USER, CHANNEL),
        Err(Dropped::Filtered)
    );

    // The divergence, as the case that would prove it broken: `match_rule`
    // matches keywords against the whole message because Go did, and on Slack
    // the whole message always begins with `<@U0BOT>`. A keyword that only
    // occurs inside that id was never typed by anybody and must not fire.
    let bot_shaped = filters("", &["u0bot"], &[]);
    assert_eq!(
        filtered_prompt(&bot_shaped, "<@U0BOT> hello", BOT_USER, CHANNEL),
        Err(Dropped::Filtered),
        "the bot's own id is not part of what the user said"
    );
}

/// #582's fourth criterion, and the one that says an upgrade changes nothing
/// for a rule that sets no filters: every mention in a matched channel runs.
#[test]
fn no_filters_runs_every_mention_in_the_channel() {
    assert_eq!(
        filtered_prompt(
            &RuleFilters::default(),
            "<@U0BOT> anything at all",
            BOT_USER,
            CHANNEL
        ),
        Ok("anything at all".to_string())
    );
}

/// The two shapes of "there is nothing to run", told apart because they read
/// differently in a log: a bare prefix, and a mention with no words after it.
#[test]
fn a_bare_prefix_and_a_bare_mention_both_run_nothing() {
    let ask = filters("/ask", &[], &[]);
    assert_eq!(
        filtered_prompt(&ask, "<@U0BOT> /ask", BOT_USER, CHANNEL),
        Err(Dropped::Filtered),
        "an empty prompt is not a match — `match_rule`'s own rule"
    );
    assert_eq!(
        filtered_prompt(&ask, "<@U0BOT>   \n ", BOT_USER, CHANNEL),
        Err(Dropped::NothingSaid),
        "nothing was said, so the prefix never came into it"
    );
    assert_eq!(
        filtered_prompt(&RuleFilters::default(), "<@U0BOT>", BOT_USER, CHANNEL),
        Err(Dropped::NothingSaid),
        "and that is true with no filters at all"
    );
}

/// `match_rule` re-checks `chat_ids`, which `select_rule_for_channel` has
/// already decided. Asserted rather than special-cased: both shapes that
/// selection can hand over say yes, so the two agree and this path can keep
/// calling the same function Telegram calls.
#[test]
fn the_matchers_channel_check_agrees_with_the_rule_selection() {
    let named = filters("", &[], &[CHANNEL]);
    assert_eq!(
        filtered_prompt(&named, "<@U0BOT> hello", BOT_USER, CHANNEL),
        Ok("hello".to_string()),
        "a rule naming this channel is the first thing selection can return"
    );
    assert_eq!(
        filtered_prompt(&RuleFilters::default(), "<@U0BOT> hello", BOT_USER, CHANNEL),
        Ok("hello".to_string()),
        "and a rule naming none is the second — the matcher reads it as every \
         channel"
    );

    // The shape selection cannot hand over, for completeness: it is the only
    // one the clause would refuse, which is why leaving it in costs nothing.
    let elsewhere = filters("", &[], &["C-other"]);
    assert_eq!(
        filtered_prompt(&elsewhere, "<@U0BOT> hello", BOT_USER, CHANNEL),
        Err(Dropped::Filtered)
    );
}

/// Every ending has a sentence, and a timeout has the same one as a failure —
/// `agent_run` reports a deadline as an `Err`, and #568's acceptance asks for
/// `ERROR_REPLY` on both.
#[test]
fn every_run_outcome_has_a_sentence() {
    let answered = RunResult {
        answer: "## Title\n\n[a](https://b)".to_string(),
        ..RunResult::default()
    };
    assert_eq!(reply_for(Ok(answered), "c"), "*Title*\n\n<https://b|a>");
    assert_eq!(reply_for(Ok(RunResult::default()), "c"), NO_RESPONSE_REPLY);
    assert_eq!(reply_for(Err("boom".to_string()), "c"), ERROR_REPLY);
    assert_eq!(
        reply_for(
            Err(crate::native::agent_run::DEADLINE_EXCEEDED.to_string()),
            "c"
        ),
        ERROR_REPLY,
        "a timeout is a failure with the same sentence"
    );
}

/// #568's last acceptance criterion, as a property of this file rather than of
/// one run: the message a stranger wrote is logged in exactly one place, and
/// that place is `debug`.
#[test]
fn the_prompt_is_logged_at_debug_and_nowhere_else() {
    // Whitespace-collapsed so the assertion survives rustfmt wrapping a call
    // across lines, which is what it does to the one line that matches.
    let source = include_str!("../inbound.rs");
    let flat = source.split_whitespace().collect::<Vec<_>>().join(" ");

    let mut carrying = Vec::new();
    let mut rest = flat.as_str();
    while let Some(at) = rest.find("log::") {
        let tail = &rest[at..];
        let end = tail.find(");").map_or(tail.len(), |offset| offset + 2);
        let call = &tail[..end];
        // The word, not one binding: the message's own text is carried by
        // whatever is called `prompt` here and by `mention.text`, and a guard
        // that named today's binding would go quiet on a rename.
        if call.contains("prompt") || call.contains("mention.text") {
            carrying.push(call.to_string());
        }
        rest = &tail[end..];
    }

    assert_eq!(
        carrying.len(),
        1,
        "exactly one log line may carry the message's own words: {carrying:?}"
    );
    assert!(
        carrying[0].starts_with("log::debug!"),
        "and it must be `debug`: {}",
        carrying[0]
    );
}

// ─── End to end ──────────────────────────────────────────────────────────────

/// The first acceptance criterion, all of it: the chat carries the rule's
/// execution settings, the thread is mapped with its permalink, and the reply
/// lands in a thread hanging off the message that started it.
#[tokio::test]
async fn a_top_level_mention_starts_a_chat_and_answers_in_its_thread() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().join("repo");
    std::fs::create_dir(&cwd).expect("mkdir repo");
    let canonical = std::fs::canonicalize(&cwd).expect("canonicalize");
    let db = migrated(dir.path(), "s-start");
    seed_rule(
        &db,
        "s-start",
        "r",
        true,
        "[]",
        "rule-model",
        cwd.to_str().expect("utf-8 path"),
        "2026-01-01 00:00:00 +0000 UTC",
    );
    let cli = fake_cli(
        dir.path(),
        "## Title\n\nsee [a](https://b)",
        "sess",
        false,
        0,
    );

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let handler = super::handler(&db, "s-start", "xoxb-t");
    finish(handler(mention(
        "<@U0BOT> summarise the day",
        "1700000000.000100",
        "",
        "s-start",
    )))
    .await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    let mapped = threads(&db);
    assert_eq!(mapped.len(), 1, "one thread, mapped");
    let (thread_ts, chat_id, permalink) = mapped[0].clone();
    assert_eq!(
        thread_ts, "1700000000.000100",
        "a top-level mention's own ts is the thread"
    );
    assert_eq!(permalink, "https://slack.example/p/1");
    assert_eq!(
        chat_title(&db, &chat_id),
        "[Slack] #general: summarise the day",
        "the channel's name, and the prompt with the bot's mention already gone"
    );
    assert_eq!(
        messages(&db, &chat_id),
        vec![
            ("user".to_string(), "summarise the day".to_string()),
            (
                "assistant".to_string(),
                "## Title\n\nsee [a](https://b)".to_string()
            ),
        ],
        "the chat holds what was said, as Markdown; only Slack sees mrkdwn"
    );

    assert_eq!(
        slack.posted(),
        vec![(
            "1700000000.000100".to_string(),
            "*Title*\n\nsee <https://b|a>".to_string()
        )],
        "one reply, in the thread, converted"
    );

    let argv = spawns(dir.path());
    assert_eq!(argv.len(), 1, "one CLI process");
    assert_eq!(flag(&argv[0].0, "--model"), Some("rule-model"));
    assert_eq!(flag(&argv[0].0, "--permission-mode"), Some("plan"));
    assert_eq!(flag(&argv[0].0, "--resume"), None, "nothing to resume yet");
    assert_eq!(
        Path::new(&argv[0].1),
        canonical,
        "and the rule's working directory is the process's own"
    );
}

/// Acceptance criteria 2 and 4 together, because they are the same run: the
/// second mention arrives while the first is still in the CLI, and it must
/// resume the same chat, in order, without a second process for it.
#[tokio::test]
async fn a_second_mention_in_the_thread_queues_and_resumes_the_same_chat() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = migrated(dir.path(), "s-resume");
    seed_rule(
        &db,
        "s-resume",
        "r",
        true,
        "[]",
        "",
        "",
        "2026-01-01 00:00:00 +0000 UTC",
    );
    // Long enough that the second mention provably arrives mid-run.
    let cli = fake_cli(dir.path(), "answer {n}", "sess", false, 1200);

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let handler = super::handler(&db, "s-resume", "xoxb-t");

    let first = tokio::spawn({
        let handler = Arc::clone(&handler);
        async move {
            handler(mention(
                "<@U0BOT> first",
                "1700000000.000100",
                "",
                "s-resume",
            ))
            .await;
        }
    });
    // Only once the first run is inside the CLI is the second one provably a
    // *concurrent* mention rather than a sequential one.
    wait_for(&busy_marker(dir.path())).await;
    let second = tokio::spawn({
        let handler = Arc::clone(&handler);
        async move {
            handler(mention(
                "<@U0BOT> second",
                "1700000000.000300",
                "1700000000.000100",
                "s-resume",
            ))
            .await;
        }
    });
    finish(async move {
        first.await.expect("the first handler");
        second.await.expect("the second handler");
    })
    .await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    assert!(
        !overlap_marker(dir.path()).exists(),
        "two turns on one thread must never have two CLI processes answering at once"
    );
    let mapped = threads(&db);
    assert_eq!(mapped.len(), 1, "one thread, one chat — the second resumed");
    let chat_id = mapped[0].1.clone();

    assert_eq!(
        slack.posted(),
        vec![
            ("1700000000.000100".to_string(), "answer 1".to_string()),
            ("1700000000.000100".to_string(), "answer 2".to_string()),
        ],
        "both replies in the same thread, in arrival order"
    );
    assert_eq!(
        messages(&db, &chat_id)
            .iter()
            .map(|(role, content)| format!("{role}:{content}"))
            .collect::<Vec<_>>(),
        vec![
            "user:first".to_string(),
            "assistant:answer 1".to_string(),
            "user:second".to_string(),
            "assistant:answer 2".to_string(),
        ],
        "one chat holds both turns"
    );

    let argv = spawns(dir.path());
    assert_eq!(argv.len(), 2, "two runs, one after the other");
    assert_eq!(flag(&argv[0].0, "--resume"), None);
    assert_eq!(
        flag(&argv[1].0, "--resume"),
        Some("sess-1"),
        "the second turn resumes the session id the first one minted"
    );
}

/// A Slack-delivered task thread (#642) as a scheduled run leaves it: task
/// `t1` with a `reply` destination and `continue_on_reply` as given, its run
/// `j0` on chat `task-chat` (session `task-sess`, both messages), and the
/// summary's thread mapped to that chat.
fn delivered_task_thread(dir: &Path, integration_id: &str, continue_on_reply: bool) -> PathBuf {
    let db = linked(dir, integration_id, "active", REPLY_ALWAYS);
    // The rule is the channel's, not the task's: only the task's flag counts.
    link_rule(&db, "r", "");
    let conn = rusqlite::Connection::open(&db).expect("open");
    conn.execute(
        "UPDATE scheduled_tasks SET continue_on_reply = ?1",
        [continue_on_reply],
    )
    .expect("set the task's flag");
    conn.execute_batch(
        "INSERT INTO chat_sessions
            (id, title, agent_slug, sdk_session_id, working_directory, created_at, updated_at)
         VALUES ('task-chat', '[Task] Triage', '', 'task-sess', '',
                 '2026-01-01 00:00:00 +0000 UTC', '2026-01-01 00:00:00 +0000 UTC');
         INSERT INTO chat_messages (session_id, role, content, blocks, timestamp)
         VALUES ('task-chat', 'user', 'write the brief', '[]', '2026-01-01 00:00:00 +0000 UTC'),
                ('task-chat', 'assistant', 'the brief', '[]', '2026-01-01 00:00:01 +0000 UTC');
         INSERT INTO job_history
            (id, task_id, task_name, agent_slug, status, started_at, chat_session_id,
             triggered_by)
         VALUES ('j0', 't1', 'Triage', '', 'success', '2026-01-01 00:00:00 +0000 UTC',
                 'task-chat', 'schedule');",
    )
    .expect("seed the task's run and its chat");
    drop(conn);
    // Exactly the row the delivery writes for the channel it mapped.
    super::insert_thread(
        &db,
        integration_id,
        CHANNEL,
        "1700000000.000100",
        "task-chat",
        "https://slack.example/p/1",
    )
    .expect("map the delivered thread");
    db
}

/// `(id, triggered_by, chat_session_id, continues_job_id)` of every run,
/// oldest first.
fn links(db_path: &Path) -> Vec<(String, String, String, String)> {
    let conn = rusqlite::Connection::open(db_path).expect("open");
    let mut stmt = conn
        .prepare(
            "SELECT id, triggered_by, chat_session_id, continues_job_id
             FROM job_history ORDER BY started_at",
        )
        .expect("prepare");
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .expect("query");
    rows.map(|row| row.expect("a row")).collect()
}

/// #686, gate g, the default: a reply in a thread a task's run answered in,
/// under a task that does **not** continue on reply — and a channel rule that
/// does, as migration 48 left every rule, but is not linked to the task — runs
/// the task again —
/// fresh, on a new chat, with no `--resume` — as one `reply` row with no link,
/// answering in the thread through the task's `reply` destination. The task's
/// chat is untouched, and a reply in a thread the delivery did not map is
/// silence.
#[tokio::test]
async fn a_reply_in_a_task_thread_runs_the_task_fresh_when_it_does_not_continue() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = delivered_task_thread(dir.path(), "s-fresh", false);
    // Migration 48 left every existing rule continuing, and none of them is
    // linked: the channel's rule flag is not the task's.
    rusqlite::Connection::open(&db)
        .expect("open")
        .execute("UPDATE trigger_rules SET continue_on_reply = 1", [])
        .expect("the migrated rule's flag");
    let cli = fake_cli(dir.path(), "dug into item {n}", "sess", false, 0);

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let handler = super::handler_with_scheduler(
        &db,
        "s-fresh",
        "xoxb-t",
        crate::native::schedule::runtime::detached(&db),
    );
    finish(handler(mention(
        "<@U0BOT> dig into item 3",
        "1700000000.000300",
        "1700000000.000100",
        "s-fresh",
    )))
    .await;
    // The same summary, posted to a second channel's thread, was not mapped.
    finish(handler(mention(
        "<@U0BOT> and here?",
        "1700000000.000500",
        "1700000000.000400",
        "s-fresh",
    )))
    .await;
    let runs = links(&db);
    assert_eq!(
        runs.len(),
        2,
        "one new run: the unmapped thread ran nothing"
    );
    let (job_id, triggered_by, chat_id, continues) = runs[1].clone();
    let deliveries = settled_deliveries(&db, &job_id, 1).await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    assert_eq!(triggered_by, "reply");
    assert_eq!(continues, "", "a fresh run continues nothing");
    assert_ne!(chat_id, "task-chat", "on a chat of its own");
    let argv = spawns(dir.path());
    assert_eq!(argv.len(), 1);
    assert_eq!(
        flag(&argv[0].0, "--resume"),
        None,
        "and a session of its own"
    );
    assert_eq!(deliveries, vec![("reply".to_string(), "sent".to_string())]);
    assert_eq!(
        slack.posted(),
        vec![(
            "1700000000.000100".to_string(),
            "dug into item 1".to_string()
        )],
        "answered in the thread, by the task's reply destination"
    );
    let first = &messages(&db, &chat_id)[0].1;
    assert!(
        first.starts_with(&format!("{TASK_PROMPT}\n\n")),
        "the task's instructions lead a fresh run"
    );
    assert!(first.contains("<event-payload source=\"reply\" id=\""));
    assert_eq!(
        messages(&db, "task-chat").len(),
        2,
        "the task's chat is untouched"
    );
    assert_eq!(
        threads(&db),
        vec![(
            "1700000000.000100".to_string(),
            "task-chat".to_string(),
            "https://slack.example/p/1".to_string()
        )],
        "the thread stays mapped to the chat it was mapped to"
    );
}

/// #686: the same reply under a task that continues on reply resumes the
/// run's chat — its session, its history — as a second row linked to the run
/// it continues, with the reply as a data block and never as the preview, and
/// one `reply` delivery in the thread. A third reply links to the second.
#[tokio::test]
async fn a_reply_in_a_task_thread_continues_the_run_when_the_task_does() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = delivered_task_thread(dir.path(), "s-continue", true);
    let cli = fake_cli(dir.path(), "dug into item {n}", "sess", false, 0);
    // Built from pieces and never printed, as the linked-mention test does.
    let said = format!("dig into item 3, key AKIA{}", "Q7ZP2M4XK9WT3HVB");
    let masked = crate::native::security_scan::scan::mask_text(&said);
    assert!(masked != said, "the fixture carries something to mask");

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let handler = super::handler_with_scheduler(
        &db,
        "s-continue",
        "xoxb-t",
        crate::native::schedule::runtime::detached(&db),
    );
    finish(handler(mention(
        &format!("<@U0BOT> {said}"),
        "1700000000.000300",
        "1700000000.000100",
        "s-continue",
    )))
    .await;
    let second = links(&db)[1].0.clone();
    settled_deliveries(&db, &second, 1).await;
    finish(handler(mention(
        "<@U0BOT> and then?",
        "1700000000.000500",
        "1700000000.000100",
        "s-continue",
    )))
    .await;
    let runs = links(&db);
    assert_eq!(runs.len(), 3);
    let third = runs[2].0.clone();
    let deliveries = settled_deliveries(&db, &third, 1).await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    assert_eq!(
        runs[1..]
            .iter()
            .map(|(_, by, chat, continues)| (by.as_str(), chat.as_str(), continues.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("reply", "task-chat", "j0"),
            ("reply", "task-chat", second.as_str()),
        ],
        "each continuation is its own row, linked to the newest run before it"
    );
    let argv = spawns(dir.path());
    assert_eq!(argv.len(), 2);
    assert_eq!(flag(&argv[0].0, "--resume"), Some("task-sess"));
    assert_eq!(
        flag(&argv[1].0, "--resume"),
        Some("sess-1"),
        "the second continuation resumes the session the first one left"
    );
    assert_eq!(deliveries, vec![("reply".to_string(), "sent".to_string())]);
    assert_eq!(
        slack.posted(),
        vec![
            (
                "1700000000.000100".to_string(),
                "dug into item 1".to_string()
            ),
            (
                "1700000000.000100".to_string(),
                "dug into item 2".to_string()
            ),
        ],
        "each answer lands in the thread, once"
    );

    let job = crate::native::tasks::get_job_history(&db, &second)
        .expect("read")
        .expect("the row");
    assert!(job.event_payload == masked, "the reply, masked");
    assert_eq!(
        job.prompt_preview, TASK_PROMPT,
        "the preview is the instructions"
    );
    let turns = messages(&db, "task-chat");
    assert_eq!(turns.len(), 6, "both turns appended to the run's chat");
    assert_eq!(turns[0].1, "write the brief");
    let prompt = &turns[2].1;
    assert!(
        !prompt.contains(TASK_PROMPT),
        "the chat already holds the instructions"
    );
    assert!(prompt.contains("<event-payload source=\"reply\" id=\""));
    assert!(prompt.contains(&format!("\">\n{masked}\n</event-payload id=\"")));
    assert!(!prompt.contains(&said), "and never raw");
    assert_eq!(chat_title(&db, "task-chat"), "[Task] Triage");
    assert_eq!(threads(&db).len(), 1, "no new thread, no new chat");
    assert_eq!(chat_count(&db), 1);
}

/// #686, gate g: a thread with no task run behind it — an unlinked rule's
/// chat, or one whose task was deleted with its runs — resumes as it always
/// did, inline and with no `job_history` row, whatever the flags say.
#[tokio::test]
async fn a_reply_in_a_chat_no_task_ran_resumes_it_as_before() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = delivered_task_thread(dir.path(), "s-orphan", true);
    rusqlite::Connection::open(&db)
        .expect("open")
        .execute("DELETE FROM job_history", [])
        .expect("no run behind the chat");
    let cli = fake_cli(dir.path(), "dug into item {n}", "sess", false, 0);

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let handler = super::handler_with_scheduler(
        &db,
        "s-orphan",
        "xoxb-t",
        crate::native::schedule::runtime::detached(&db),
    );
    finish(handler(mention(
        "<@U0BOT> dig into item 3",
        "1700000000.000300",
        "1700000000.000100",
        "s-orphan",
    )))
    .await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    assert!(links(&db).is_empty(), "a resume is not a run");
    let argv = spawns(dir.path());
    assert_eq!(argv.len(), 1);
    assert_eq!(flag(&argv[0].0, "--resume"), Some("task-sess"));
    assert_eq!(
        slack.posted(),
        vec![(
            "1700000000.000100".to_string(),
            "dug into item 1".to_string()
        )],
        "answered inline"
    );
    assert_eq!(
        messages(&db, "task-chat").last(),
        Some(&("assistant".to_string(), "dug into item 1".to_string())),
        "the words were the prompt on this path, as they always were"
    );
}

/// The prefix decides on a run, and it decides on **every** message in the
/// channel — including a reply inside the thread that run opened.
///
/// Two things nothing else pins. First, the positive half of #582's criterion 1:
/// the prefix-*stripped* remainder is what reaches the chat and the chat title,
/// not the raw mention — and the mention that fails the prefix reaches no CLI at
/// all. (The prompt travels to the CLI on stdin, which `spawns` does not record;
/// the chat's own message row is the observable, and it is written by the run.)
/// Second, the follow-up rule stated in this module's header: a
/// mention in one of Agento's own threads is filtered exactly like the one that
/// started it, because `accept` decides before the thread map is read. A rule
/// with a prefix therefore wants that prefix on every message, and the reply
/// that omits it is silence — no run, no message on the chat, nothing posted.
#[tokio::test]
async fn a_prefixed_rule_gates_the_follow_up_in_its_own_thread_too() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = migrated(dir.path(), "s-prefix");
    seed_filtered_rule(
        &db,
        "s-prefix",
        "r",
        true,
        "[]",
        "",
        "",
        "2026-01-01 00:00:00 +0000 UTC",
        "/ask",
        "[]",
    );
    let cli = fake_cli(dir.path(), "answer {n}", "sess", false, 0);

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let handler = super::handler(&db, "s-prefix", "xoxb-t");

    // Awaited one at a time: this is about what each mention decides, and the
    // concurrent case is `a_second_mention_in_the_thread_queues_and_resumes…`.
    finish(handler(mention(
        "<@U0BOT> /ask deploy staging",
        "1700000000.000100",
        "",
        "s-prefix",
    )))
    .await;
    finish(handler(mention(
        "<@U0BOT> and the database?",
        "1700000000.000200",
        "1700000000.000100",
        "s-prefix",
    )))
    .await;
    finish(handler(mention(
        "<@U0BOT> /ask and the database?",
        "1700000000.000300",
        "1700000000.000100",
        "s-prefix",
    )))
    .await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    let mapped = threads(&db);
    assert_eq!(
        mapped.len(),
        1,
        "one thread, opened by the mention that matched"
    );
    let chat_id = mapped[0].1.clone();

    assert_eq!(
        messages(&db, &chat_id)
            .iter()
            .map(|(role, content)| format!("{role}:{content}"))
            .collect::<Vec<_>>(),
        vec![
            "user:deploy staging".to_string(),
            "assistant:answer 1".to_string(),
            "user:and the database?".to_string(),
            "assistant:answer 2".to_string(),
        ],
        "the prompt is the prefix-stripped remainder, and the un-prefixed \
         follow-up between the two never reached the chat at all"
    );
    assert_eq!(
        slack.posted(),
        vec![
            ("1700000000.000100".to_string(), "answer 1".to_string()),
            ("1700000000.000100".to_string(), "answer 2".to_string()),
        ],
        "two answers for three mentions: the one that failed the prefix said \
         nothing at all"
    );
    assert_eq!(
        spawns(dir.path()).len(),
        2,
        "and started no third `claude` run"
    );
    assert_eq!(
        chat_title(&db, &chat_id),
        "[Slack] #general: deploy staging",
        "the title is built from the prompt that ran, not the raw mention"
    );
}

/// Acceptance criterion 3's two handler-side ignores. A mention from a bot is
/// the third, and it never reaches this module — `Envelope::app_mention` drops
/// it, where `a_bot_authored_app_mention_is_not_work` pins it.
#[tokio::test]
async fn an_unmapped_thread_and_an_empty_remainder_produce_nothing() {
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = migrated(dir.path(), "s-ignore");
    seed_rule(
        &db,
        "s-ignore",
        "r",
        true,
        "[]",
        "",
        "",
        "2026-01-01 00:00:00 +0000 UTC",
    );
    // No `AGENTO_CLAUDE_EXECUTABLE` at all: a run reaching the CLI here would
    // fail loudly rather than quietly answering.
    let handler = super::handler(&db, "s-ignore", "xoxb-t");

    finish(handler(mention(
        "<@U0BOT> hello",
        "1700000000.000300",
        "1700000000.000100",
        "s-ignore",
    )))
    .await;
    finish(handler(mention(
        "  <@U0BOT>  ",
        "1700000000.000400",
        "",
        "s-ignore",
    )))
    .await;
    set_api_base(None);

    assert!(threads(&db).is_empty(), "no thread was mapped");
    assert!(
        slack.posted().is_empty(),
        "and nothing was said in the channel"
    );
    let conn = rusqlite::Connection::open(&db).expect("open");
    let chats: i64 = conn
        .query_row("SELECT count(*) FROM chat_sessions", [], |row| row.get(0))
        .expect("count");
    assert_eq!(chats, 0, "no chat was created");
}

/// #582's fifth criterion, end to end: a mention that matches the channel and
/// fails that rule's filters is dropped outright. It must **not** fall through
/// to the workspace-wide default, which would make a prefix widen what runs
/// instead of narrowing it.
#[tokio::test]
async fn a_mention_the_channels_rule_refuses_never_falls_through_to_the_default() {
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = migrated(dir.path(), "s-filter");
    // The channel's own rule wants `/ask`; the workspace default wants nothing
    // and would answer every mention if selection ever reached it.
    seed_filtered_rule(
        &db,
        "s-filter",
        "channel",
        true,
        &format!("[\"{CHANNEL}\"]"),
        "",
        "",
        "2026-01-01 00:00:00 +0000 UTC",
        "/ask",
        "[]",
    );
    seed_rule(
        &db,
        "s-filter",
        "default",
        true,
        "[]",
        "",
        "",
        "2026-01-02 00:00:00 +0000 UTC",
    );
    // No `AGENTO_CLAUDE_EXECUTABLE` at all: anything that reached a run would
    // fail loudly and answer `ERROR_REPLY`, so silence here is silence.
    let handler = super::handler(&db, "s-filter", "xoxb-t");

    finish(handler(mention(
        "<@U0BOT> what is the status",
        "1700000000.000100",
        "",
        "s-filter",
    )))
    .await;
    set_api_base(None);

    assert!(
        slack.posted().is_empty(),
        "a filtered mention says nothing at all"
    );
    assert!(threads(&db).is_empty(), "and maps no thread");
    let conn = rusqlite::Connection::open(&db).expect("open");
    let chats: i64 = conn
        .query_row("SELECT count(*) FROM chat_sessions", [], |row| row.get(0))
        .expect("count");
    assert_eq!(chats, 0, "and starts no chat under the default rule either");
}

/// A failing run still answers, and the chat still holds what was asked — the
/// failure is visible in Slack *and* in the app.
#[tokio::test]
async fn a_failed_run_answers_the_failure_sentence_and_keeps_the_question() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = migrated(dir.path(), "s-fail");
    seed_rule(
        &db,
        "s-fail",
        "r",
        true,
        "[]",
        "",
        "",
        "2026-01-01 00:00:00 +0000 UTC",
    );
    let cli = fake_cli(dir.path(), "not reached", "sess", true, 0);

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let handler = super::handler(&db, "s-fail", "xoxb-t");
    finish(handler(mention(
        "<@U0BOT> break",
        "1700000000.000100",
        "",
        "s-fail",
    )))
    .await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    assert_eq!(
        slack.posted(),
        vec![("1700000000.000100".to_string(), ERROR_REPLY.to_string())]
    );
    let chat_id = threads(&db)[0].1.clone();
    assert_eq!(
        messages(&db, &chat_id),
        vec![("user".to_string(), "break".to_string())],
        "the question is stored with no answer, so the failure is visible in the app too"
    );
}

/// #694: an unlinked rule has no task, so nothing makes its run `full`. A rule
/// that stores `bypass` is fail-open, so the runner refuses it before a
/// subprocess exists, and the mention is answered with the failure sentence.
#[tokio::test]
async fn a_bypass_rule_is_refused_answered_and_spawns_nothing() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = migrated(dir.path(), "s-bypass");
    seed_rule(
        &db,
        "s-bypass",
        "r",
        true,
        "[]",
        "",
        "",
        "2026-01-01 00:00:00 +0000 UTC",
    );
    rusqlite::Connection::open(&db)
        .expect("open")
        .execute("UPDATE trigger_rules SET permission_mode = 'bypass'", [])
        .expect("store bypass");
    let cli = fake_cli(dir.path(), "must not run", "sess", false, 0);

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let handler = super::handler(&db, "s-bypass", "xoxb-t");
    finish(handler(mention(
        "<@U0BOT> do it",
        "1700000000.000700",
        "",
        "s-bypass",
    )))
    .await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    assert_eq!(
        slack.posted(),
        vec![("1700000000.000700".to_string(), ERROR_REPLY.to_string())]
    );
    assert!(spawns(dir.path()).is_empty(), "nothing was spawned");
}

/// #565's selection rule, as the user experiences it: turning a channel's own
/// rule off silences that channel and leaves every other channel answering.
#[tokio::test]
async fn a_disabled_channel_rule_silences_that_channel_only() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = migrated(dir.path(), "s-off");
    // Oldest first, as `load_rules` returns them: the workspace default, then
    // the channel-specific rule that is switched off.
    seed_rule(
        &db,
        "s-off",
        "default",
        true,
        "[]",
        "",
        "",
        "2026-01-01 00:00:00 +0000 UTC",
    );
    seed_rule(
        &db,
        "s-off",
        "silenced",
        false,
        r#"["C1"]"#,
        "",
        "",
        "2026-02-01 00:00:00 +0000 UTC",
    );
    let cli = fake_cli(dir.path(), "answered", "sess", false, 0);

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let handler = super::handler(&db, "s-off", "xoxb-t");

    // `CHANNEL` is the silenced one.
    finish(handler(mention(
        "<@U0BOT> hello",
        "1700000000.000100",
        "",
        "s-off",
    )))
    .await;
    assert!(
        slack.posted().is_empty(),
        "a disabled channel-specific rule is that channel's off switch, not a \
         fall-through to the workspace default"
    );

    let mut elsewhere = mention("<@U0BOT> hello", "1700000000.000200", "", "s-off");
    elsewhere.channel = "C2".to_string();
    finish(handler(elsewhere)).await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    assert_eq!(
        slack.posted(),
        vec![("1700000000.000200".to_string(), "answered".to_string())],
        "and every other channel still runs on the workspace default"
    );
}

/// Review round 1, finding 4: the one Slack failure the handler cannot work
/// around must not answer into a thread Agento never started.
///
/// #582 moved the *resolution* into `accept`, before the queue, because the
/// filters cannot read a mention until the bot's own id has stripped it — but
/// the `ERROR_REPLY` stayed in `turn`, behind the mapping decision, for exactly
/// this reason. A stranger's thread gets nothing; a thread of Agento's own gets
/// the failure sentence, because silence there is the outcome that is never
/// allowed.
#[tokio::test]
async fn an_auth_failure_answers_only_in_a_thread_agento_started() {
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    slack
        .auth_works
        .store(false, std::sync::atomic::Ordering::Relaxed);
    let dir = tempfile::tempdir().expect("tempdir");
    let db = migrated(dir.path(), "s-auth");
    seed_rule(
        &db,
        "s-auth",
        "r",
        true,
        "[]",
        "",
        "",
        "2026-01-01 00:00:00 +0000 UTC",
    );
    let handler = super::handler(&db, "s-auth", "xoxb-t");

    finish(handler(mention(
        "<@U0BOT> hello",
        "1700000000.000300",
        "1700000000.000100",
        "s-auth",
    )))
    .await;
    assert!(
        slack.posted().is_empty(),
        "a mention in an unmapped thread produces no reply, whatever else failed"
    );

    finish(handler(mention(
        "<@U0BOT> hello",
        "1700000000.000400",
        "",
        "s-auth",
    )))
    .await;
    set_api_base(None);
    assert_eq!(
        slack.posted(),
        vec![("1700000000.000400".to_string(), ERROR_REPLY.to_string())],
        "and a top-level mention, whose thread is Agento's own, is told"
    );
    assert!(
        threads(&db).is_empty(),
        "no chat is started for a mention that cannot be read"
    );
}

/// Review round 1, finding 2: the dispatcher's ten permits bound `claude`
/// subprocesses, so they are taken around the **run** and not around the
/// handler.
///
/// Structural rather than behavioural on purpose: the semaphore is a process
/// global shared with every other transport, so a test that drained it to
/// observe the difference would stall unrelated tests in this binary. What can
/// be pinned deterministically is *where* it is taken, and moving it back is a
/// one-line change that nothing else would notice — ten mentions queued in one
/// Slack thread would silently hold every permit while one of them ran.
#[test]
fn the_global_bound_is_taken_around_the_run_and_not_around_the_wait() {
    let flat = include_str!("../inbound.rs")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let acquire = flat
        .find("dispatcher::semaphore().acquire()")
        .expect("the run must take the dispatcher's permit");
    let prompt_line = flat
        .find("\"slack mention prompt")
        .expect("the turn logs its prompt before it runs");
    let run = flat
        .find("agent_run::runner() .resume(")
        .expect("the turn resumes the chat through the runner");
    // The linked arm (#685) takes the same permit, around its own run.
    let event_acquire = flat[run..]
        .find("dispatcher::semaphore().acquire()")
        .map(|at| run + at)
        .expect("the event run must take the dispatcher's permit too");
    let event_run = flat
        .find("executor::run_admitted(")
        .expect("the linked arm runs the admitted event");
    assert!(
        event_acquire < event_run,
        "the event run's permit is taken immediately before the run"
    );
    // #691: and after the task's own limiter, so an event waiting in its
    // task's queue holds none of the ten.
    let admit = flat
        .find("executor::admit_event(")
        .expect("the linked arm passes the task's limiter");
    assert!(
        admit < event_acquire,
        "admission comes before the dispatcher's permit"
    );
    // Presence alone would stay green if the acquire moved back to `accept`,
    // which is the regression this test is named for. Its *position* is the
    // claim: after the chat has been resolved, immediately before the run.
    assert!(
        prompt_line < acquire && acquire < run,
        "the permit must be taken between resolving the chat and running it, \
         not while a mention waits for its thread's turn"
    );
    assert!(
        !include_str!("../socket.rs").contains("semaphore()"),
        "and the transport must not take it: a mention waiting for its thread's \
         turn is not a `claude` subprocess"
    );
}

/// #568's acceptance criterion 5, through the code that actually sends: a long
/// answer arrives as consecutive messages in one thread.
///
/// `mrkdwn::split` has its own table, but `post`'s loop runs at one chunk in
/// every other test here — so posting the answer whole, or firing the chunks
/// concurrently (which `post`'s own doc says renders a thread backwards), would
/// leave the whole suite green.
#[tokio::test]
async fn a_long_answer_arrives_as_consecutive_messages_in_one_thread() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = migrated(dir.path(), "s-long");
    seed_rule(
        &db,
        "s-long",
        "r",
        true,
        "[]",
        "",
        "",
        "2026-01-01 00:00:00 +0000 UTC",
    );
    let answer = "x".repeat(10_000);
    let cli = fake_cli(dir.path(), &answer, "sess", false, 0);

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let handler = super::handler(&db, "s-long", "xoxb-t");
    finish(handler(mention(
        "<@U0BOT> at length",
        "1700000000.000100",
        "",
        "s-long",
    )))
    .await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    let posted = slack.posted();
    assert_eq!(
        posted.len(),
        3,
        "10000 characters over a 4000 limit is three"
    );
    assert!(
        posted
            .iter()
            .all(|(thread, _)| thread == "1700000000.000100"),
        "every chunk in the same thread"
    );
    assert_eq!(
        posted
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<String>(),
        answer,
        "in order, and losing nothing"
    );
}

// ─── A rule linked to a task (#685) ──────────────────────────────────────────

const TASK_PROMPT: &str = "Triage what the sender reports.";

/// An active (or `status`) task `t1` carrying `destinations` as stored.
fn seed_task(db_path: &Path, status: &str, destinations: &str) {
    let conn = rusqlite::Connection::open(db_path).expect("open");
    conn.execute(
        "INSERT INTO scheduled_tasks
            (id, name, prompt, schedule_type, schedule_config, status, destinations,
             run_count, stop_after_count, created_at, updated_at)
         VALUES ('t1', 'Triage', ?1, 'interval', '{}', ?2, ?3, 0, 0,
                 '2026-01-01 00:00:00 +0000 UTC', '2026-01-01 00:00:00 +0000 UTC')",
        rusqlite::params![TASK_PROMPT, status, destinations],
    )
    .expect("seed the task");
}

/// What the API's rule `PUT` does to link a rule: #687's picker is not built.
fn link_rule(db_path: &Path, rule_id: &str, task_id: &str) {
    let conn = rusqlite::Connection::open(db_path).expect("open");
    let changed = conn
        .execute(
            "UPDATE trigger_rules SET task_id = ?2 WHERE id = ?1",
            [rule_id, task_id],
        )
        .expect("link the rule");
    assert_eq!(changed, 1, "the rule exists");
}

/// One integration, one unfiltered rule `r` carrying settings of its own, and
/// that rule linked to task `t1`.
fn linked(dir: &Path, integration_id: &str, status: &str, destinations: &str) -> PathBuf {
    let db = migrated(dir, integration_id);
    seed_rule(
        &db,
        integration_id,
        "r",
        true,
        "[]",
        "rule-model",
        "",
        "2026-01-01 00:00:00 +0000 UTC",
    );
    seed_task(&db, status, destinations);
    link_rule(&db, "r", "t1");
    // `migrated`'s row is enough for a handler, which is handed its token. A
    // `reply` delivery resolves the token itself, behind the registry's
    // enabled-and-authenticated check, so the row has to pass that too.
    rusqlite::Connection::open(&db)
        .expect("open")
        .execute(
            r#"UPDATE integrations
               SET auth = '{}', credentials = '{"auth_mode":"bot_token","bot_token":"xoxb-t"}'"#,
            [],
        )
        .expect("authenticate the integration");
    db
}

/// `(id, triggered_by, event_payload, status, chat_session_id)` of every run.
fn jobs(db_path: &Path) -> Vec<(String, String, String, String, String)> {
    let conn = rusqlite::Connection::open(db_path).expect("open");
    let mut stmt = conn
        .prepare(
            "SELECT id, triggered_by, event_payload, status, chat_session_id
             FROM job_history ORDER BY started_at",
        )
        .expect("prepare");
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .expect("query");
    rows.map(|row| row.expect("a row")).collect()
}

/// `(type, status)` of a run's deliveries once `n` of them have settled.
/// Delivery is spawned, never awaited by the run, so this is a poll.
async fn settled_deliveries(db_path: &Path, job_id: &str, n: usize) -> Vec<(String, String)> {
    use crate::native::schedule::delivery::tests::rows;
    for _ in 0..1000 {
        let found = rows(db_path, job_id);
        if found.len() == n && found.iter().all(|row| row.3 != "pending") {
            return found.into_iter().map(|row| (row.1, row.3)).collect();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("deliveries never settled: {:?}", rows(db_path, job_id));
}

const REPLY_ALWAYS: &str = r#"[{"type":"reply","when":"always"}]"#;

/// The first acceptance criterion: one run, recorded as Slack's, of the
/// **task** — its instructions, with what was said as a data block — and the
/// answer arriving in the thread as the task's `reply` delivery, once.
#[tokio::test]
async fn a_linked_rules_mention_runs_the_task_and_replies_through_delivery() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = linked(dir.path(), "s-linked", "active", REPLY_ALWAYS);
    let cli = fake_cli(dir.path(), "triaged {n}", "sess", false, 0);
    // Built from pieces, and never printed: the Credentials Checker must see a
    // key in what was said, and nothing else here may.
    let said = format!("the deploy broke, key AKIA{}", "Q7ZP2M4XK9WT3HVB");
    let masked = crate::native::security_scan::scan::mask_text(&said);
    assert!(masked != said, "the fixture carries something to mask");

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let handler = super::handler_with_scheduler(
        &db,
        "s-linked",
        "xoxb-t",
        crate::native::schedule::runtime::detached(&db),
    );
    finish(handler(mention(
        &format!("<@U0BOT> {said}"),
        "1700000000.000100",
        "",
        "s-linked",
    )))
    .await;
    let runs = jobs(&db);
    assert_eq!(runs.len(), 1, "exactly one job_history row");
    let (job_id, triggered_by, payload, status, chat_id) = runs[0].clone();
    // The reply is the delivery's, which the run does not wait for.
    let deliveries = settled_deliveries(&db, &job_id, 1).await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    assert_eq!(triggered_by, "slack");
    assert_eq!(status, "success");
    assert!(payload == masked, "the stripped, filtered text, masked");
    assert_eq!(
        deliveries,
        vec![("reply".to_string(), "sent".to_string())],
        "one reply delivery, sent"
    );
    assert_eq!(
        slack.posted(),
        vec![("1700000000.000100".to_string(), "triaged 1".to_string())],
        "one post, in the mention's thread — the handler itself answered nothing"
    );

    let argv = spawns(dir.path());
    assert_eq!(argv.len(), 1, "one CLI process");
    assert_ne!(
        flag(&argv[0].0, "--model"),
        Some("rule-model"),
        "the rule's settings are not the task's"
    );
    assert_ne!(flag(&argv[0].0, "--permission-mode"), Some("plan"));

    // The prompt reaches the CLI on stdin; the chat's own first message is the
    // record of it.
    let turns = messages(&db, &chat_id);
    let prompt = &turns[0].1;
    assert!(
        prompt.starts_with(&format!("{TASK_PROMPT}\n\n")),
        "the task's instructions lead"
    );
    assert!(prompt.contains("<event-payload source=\"slack\" id=\""));
    assert!(
        prompt.contains(&format!("\">\n{masked}\n</event-payload id=\"")),
        "what was said is the data block, masked"
    );
    assert!(!prompt.contains(&said), "and never raw");
}

/// The second: the mention's thread is mapped to the run's chat. A reply in
/// it is the task's again (#686): with neither the task's nor the linked
/// rule's `continue_on_reply` on, a fresh run with no `--resume`; with the
/// linked rule's on, a continuation of the run, which is how a migrated rule
/// keeps continuing once linked.
#[tokio::test]
async fn a_linked_mentions_thread_is_mapped_and_a_reply_follows_the_flags() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    for rule_continues in [false, true] {
        let _base = api_base_lock().await;
        let slack = fake_slack().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let db = linked(dir.path(), "s-linked-2", "active", REPLY_ALWAYS);
        rusqlite::Connection::open(&db)
            .expect("open")
            .execute(
                "UPDATE trigger_rules SET continue_on_reply = ?1",
                [rule_continues],
            )
            .expect("set the rule's flag");
        let cli = fake_cli(dir.path(), "answer {n}", "sess", false, 0);

        let _env = env_lock().lock().await;
        // FIXME: Audit that the environment access only happens in single-threaded code.
        unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
        let handler = super::handler_with_scheduler(
            &db,
            "s-linked-2",
            "xoxb-t",
            crate::native::schedule::runtime::detached(&db),
        );
        finish(handler(mention(
            "<@U0BOT> first",
            "1700000000.000100",
            "",
            "s-linked-2",
        )))
        .await;
        let runs = links(&db);
        assert_eq!(runs.len(), 1);
        let (job_id, chat_id) = (runs[0].0.clone(), runs[0].2.clone());
        settled_deliveries(&db, &job_id, 1).await;
        assert_eq!(
            threads(&db),
            vec![(
                "1700000000.000100".to_string(),
                chat_id.clone(),
                "https://slack.example/p/1".to_string()
            )],
            "(integration, channel, mention ts) → the run's chat"
        );

        finish(handler(mention(
            "<@U0BOT> and then?",
            "1700000000.000300",
            "1700000000.000100",
            "s-linked-2",
        )))
        .await;
        let runs = links(&db);
        assert_eq!(runs.len(), 2, "the reply is a run of the task");
        settled_deliveries(&db, &runs[1].0, 1).await;
        // FIXME: Audit that the environment access only happens in single-threaded code.
        unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
        set_api_base(None);

        let argv = spawns(dir.path());
        assert_eq!(argv.len(), 2);
        let (_, by, reply_chat, continues) = &runs[1];
        assert_eq!(by, "reply");
        if rule_continues {
            assert_eq!(flag(&argv[1].0, "--resume"), Some("sess-1"));
            assert_eq!((reply_chat, continues), (&chat_id, &job_id));
            assert_eq!(
                messages(&db, &chat_id).last(),
                Some(&("assistant".to_string(), "answer 2".to_string())),
                "appended to the run's chat"
            );
        } else {
            assert_eq!(flag(&argv[1].0, "--resume"), None);
            assert_ne!(reply_chat, &chat_id);
            assert_eq!(continues, "");
        }
        assert_eq!(
            slack.posted(),
            vec![
                ("1700000000.000100".to_string(), "answer 1".to_string()),
                ("1700000000.000100".to_string(), "answer 2".to_string()),
            ],
            "both answers are reply deliveries, in one thread"
        );
    }
}

/// The reply is not implied: a linked task without a `reply` destination runs
/// and is recorded, and Slack hears nothing.
#[tokio::test]
async fn a_linked_task_with_no_reply_destination_runs_and_stays_silent() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = linked(dir.path(), "s-quiet", "active", "[]");
    let cli = fake_cli(dir.path(), "answer {n}", "sess", false, 0);

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let handler = super::handler_with_scheduler(
        &db,
        "s-quiet",
        "xoxb-t",
        crate::native::schedule::runtime::detached(&db),
    );
    finish(handler(mention(
        "<@U0BOT> anything",
        "1700000000.000100",
        "",
        "s-quiet",
    )))
    .await;
    let runs = jobs(&db);
    assert_eq!(runs.len(), 1, "it ran, and the run is recorded");
    assert_eq!(
        (runs[0].1.as_str(), runs[0].3.as_str()),
        ("slack", "success")
    );
    // Nothing to wait for by name, so give a stray delivery time to show.
    tokio::time::sleep(Duration::from_millis(300)).await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    assert_eq!(slack.posted(), vec![], "nothing posted");
    assert!(
        crate::native::schedule::delivery::tests::rows(&db, &runs[0].0).is_empty(),
        "and no delivery row"
    );
    assert_eq!(threads(&db).len(), 1, "the thread is still mapped");
}

/// #691: a mention the task's run limits refuse — past its queue, or past
/// its hourly cap — posts nothing, writes no row and reaches no CLI. Each is
/// counted on the task, which is the only record it leaves.
#[tokio::test]
async fn a_mention_refused_by_the_tasks_run_limits_is_silent_and_counted() {
    use crate::native::schedule::limiter::Limits;
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = linked(dir.path(), "s-limited", "active", REPLY_ALWAYS);
    let cli = fake_cli(dir.path(), "answer {n}", "sess", false, 0);
    let conn = rusqlite::Connection::open(&db).expect("open");
    conn.execute(
        "UPDATE scheduled_tasks SET max_queued_events = 1, max_runs_per_hour = 3",
        [],
    )
    .expect("tighten the limits");

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let scheduler = crate::native::schedule::runtime::detached(&db);
    let handler = super::handler_with_scheduler(&db, "s-limited", "xoxb-t", Arc::clone(&scheduler));

    // The task's one slot and its one queue place are both taken.
    let limits = Limits {
        concurrent: 1,
        queued: 1,
        per_hour: 3,
    };
    let now = chrono::Utc::now();
    let running = scheduler
        .limiter()
        .admit("t1", limits, now)
        .await
        .expect("the slot");
    let queued = {
        let scheduler = Arc::clone(&scheduler);
        tokio::spawn(async move { scheduler.limiter().admit("t1", limits, now).await })
    };
    for _ in 0..1000 {
        if scheduler.limiter().load("t1") == (1, 1) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(scheduler.limiter().load("t1"), (1, 1));
    finish(handler(mention(
        "<@U0BOT> past the queue",
        "1700000000.000100",
        "",
        "s-limited",
    )))
    .await;

    // The running event and the queued one are two of the hour already, so
    // at a cap of two the next mention is rate-limited rather than dropped.
    conn.execute("UPDATE scheduled_tasks SET max_runs_per_hour = 2", [])
        .expect("lower the cap");
    finish(handler(mention(
        "<@U0BOT> past the cap",
        "1700000000.000200",
        "",
        "s-limited",
    )))
    .await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    assert_eq!(slack.posted(), vec![], "neither refusal says anything");
    assert!(jobs(&db).is_empty(), "nor writes a job_history row");
    assert!(spawns(dir.path()).is_empty(), "nor reaches a CLI");
    assert!(threads(&db).is_empty(), "nor maps a thread");
    let counts: (i64, i64) = conn
        .query_row(
            "SELECT dropped_event_count, rate_limited_event_count FROM scheduled_tasks
             WHERE id = 't1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("counters");
    assert_eq!(counts, (1, 1), "one dropped, one rate-limited");
    drop(running);
    queued.abort();
}

/// Every refusal writes no row. Pause is the off switch and is silent; a task
/// that is gone, or a process with no scheduler, answers the failure sentence
/// — and none of them falls back to running the sender's words as a prompt.
#[tokio::test]
async fn a_paused_linked_task_is_silent_and_a_dangling_one_answers_the_failure_sentence() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = linked(dir.path(), "s-refused", "paused", REPLY_ALWAYS);
    let cli = fake_cli(dir.path(), "answer {n}", "sess", false, 0);

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let handler = super::handler_with_scheduler(
        &db,
        "s-refused",
        "xoxb-t",
        crate::native::schedule::runtime::detached(&db),
    );
    finish(handler(mention(
        "<@U0BOT> while paused",
        "1700000000.000100",
        "",
        "s-refused",
    )))
    .await;
    assert_eq!(slack.posted(), vec![], "a paused task says nothing");

    link_rule(&db, "r", "t-gone");
    finish(handler(mention(
        "<@U0BOT> while dangling",
        "1700000000.000200",
        "",
        "s-refused",
    )))
    .await;

    // The production constructor in a process that schedules nothing.
    link_rule(&db, "r", "t1");
    rusqlite::Connection::open(&db)
        .expect("open")
        .execute("UPDATE scheduled_tasks SET status = 'active'", [])
        .expect("resume the task");
    let unscheduled = super::handler(&db, "s-refused", "xoxb-t");
    finish(unscheduled(mention(
        "<@U0BOT> with no scheduler",
        "1700000000.000300",
        "",
        "s-refused",
    )))
    .await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    assert_eq!(
        slack.posted(),
        vec![
            ("1700000000.000200".to_string(), ERROR_REPLY.to_string()),
            ("1700000000.000300".to_string(), ERROR_REPLY.to_string()),
        ],
        "the dangling link and the missing scheduler each answer once, in their own thread"
    );
    assert!(jobs(&db).is_empty(), "no refusal writes a job_history row");
    assert!(spawns(dir.path()).is_empty(), "and none reached a CLI");
    assert!(threads(&db).is_empty(), "nor mapped a thread");
    let chats: i64 = rusqlite::Connection::open(&db)
        .expect("open")
        .query_row("SELECT count(*) FROM chat_sessions", [], |row| row.get(0))
        .expect("count");
    assert_eq!(chats, 0, "nor started a chat of the rule's own");
}

/// Linking a rule changes what a *top-level* mention does and nothing else: a
/// thread mapped before the link still resumes its chat, inline, with no run.
#[tokio::test]
async fn an_existing_thread_resumes_even_when_its_rule_is_now_linked() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = linked(dir.path(), "s-older", "active", REPLY_ALWAYS);
    rusqlite::Connection::open(&db)
        .expect("open")
        .execute_batch(
            "INSERT INTO chat_sessions
                (id, title, agent_slug, sdk_session_id, working_directory, created_at, updated_at)
             VALUES ('old-chat', '[Slack] #general: earlier', '', 'old-sess', '',
                     '2026-01-01 00:00:00 +0000 UTC', '2026-01-01 00:00:00 +0000 UTC');",
        )
        .expect("seed the earlier chat");
    super::insert_thread(
        &db,
        "s-older",
        CHANNEL,
        "1700000000.000100",
        "old-chat",
        "https://slack.example/p/1",
    )
    .expect("map the earlier thread");
    let cli = fake_cli(dir.path(), "answer {n}", "sess", false, 0);

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let handler = super::handler_with_scheduler(
        &db,
        "s-older",
        "xoxb-t",
        crate::native::schedule::runtime::detached(&db),
    );
    finish(handler(mention(
        "<@U0BOT> carry on",
        "1700000000.000300",
        "1700000000.000100",
        "s-older",
    )))
    .await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    assert!(jobs(&db).is_empty(), "a resume is not a run");
    let argv = spawns(dir.path());
    assert_eq!(argv.len(), 1);
    assert_eq!(flag(&argv[0].0, "--resume"), Some("old-sess"));
    assert_eq!(
        slack.posted(),
        vec![("1700000000.000100".to_string(), "answer 1".to_string())],
        "answered inline, as before the link"
    );
    assert_eq!(
        messages(&db, "old-chat"),
        vec![
            ("user".to_string(), "carry on".to_string()),
            ("assistant".to_string(), "answer 1".to_string()),
        ],
        "the words are the prompt on this path, as they always were"
    );
}

// ─── Allowed users (#688) ────────────────────────────────────────────────────

/// `t1`'s dropped-event counter.
fn dropped_events(db_path: &Path) -> i64 {
    rusqlite::Connection::open(db_path)
        .expect("open")
        .query_row(
            "SELECT dropped_event_count FROM scheduled_tasks WHERE id = 't1'",
            [],
            |row| row.get(0),
        )
        .expect("the task exists")
}

fn chat_count(db_path: &Path) -> i64 {
    rusqlite::Connection::open(db_path)
        .expect("open")
        .query_row("SELECT COUNT(*) FROM chat_sessions", [], |row| row.get(0))
        .expect("count chats")
}

/// `mention`, from `user` rather than from [`SENDER`].
fn mention_from(user: &str, text: &str, ts: &str, integration_id: &str) -> AppMention {
    let mut mention = mention(text, ts, "", integration_id);
    mention.user = user.to_string();
    mention
}

/// The issue's gate: a mention from a user the rule does not list is no run, no
/// chat, no mapped thread and no reply, and the linked task counts it once. A
/// mention that names no user at all is refused the same way, and so is every
/// mention under a rule that lists nobody.
#[tokio::test]
async fn a_mention_from_an_unlisted_user_runs_nothing_and_is_counted_on_the_task() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = linked(dir.path(), "s-users", "active", REPLY_ALWAYS);
    let cli = fake_cli(dir.path(), "answer {n}", "sess", false, 0);

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let handler = super::handler_with_scheduler(
        &db,
        "s-users",
        "xoxb-t",
        crate::native::schedule::runtime::detached(&db),
    );
    finish(handler(mention_from(
        "U9STRANGER",
        "<@U0BOT> run it",
        "1700000000.000100",
        "s-users",
    )))
    .await;
    assert_eq!(dropped_events(&db), 1, "counted exactly once");

    finish(handler(mention_from(
        "",
        "<@U0BOT> run it",
        "1700000000.000200",
        "s-users",
    )))
    .await;
    // Case is part of a Slack id: `u1` is not `U1`.
    finish(handler(mention_from(
        &SENDER.to_lowercase(),
        "<@U0BOT> run it",
        "1700000000.000300",
        "s-users",
    )))
    .await;
    assert_eq!(dropped_events(&db), 3);

    // A rule that lists nobody answers nobody, the listed sender included.
    rusqlite::Connection::open(&db)
        .expect("open")
        .execute("UPDATE trigger_rules SET filter_user_ids = '[]'", [])
        .expect("clear the list");
    finish(handler(mention(
        "<@U0BOT> run it",
        "1700000000.000400",
        "",
        "s-users",
    )))
    .await;
    // Nothing to wait for by name, so give a stray run time to show.
    tokio::time::sleep(Duration::from_millis(300)).await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    assert_eq!(dropped_events(&db), 4);
    assert!(
        slack.calls().is_empty(),
        "nothing was asked of Slack, `auth.test` included: {:?}",
        slack.calls()
    );
    assert!(jobs(&db).is_empty(), "no run was recorded");
    assert!(threads(&db).is_empty(), "no thread was mapped");
    assert_eq!(chat_count(&db), 0, "no chat was created");
}

/// The sender is decided before the prefix and keywords: an unlisted user whose
/// text would also fail the prefix is a dropped sender (counted, no
/// `auth.test`), while the listed user failing the same prefix is an ordinary
/// filtered mention, which is not counted.
#[tokio::test]
async fn the_sender_is_checked_before_the_prefix_and_before_auth_test() {
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = migrated(dir.path(), "s-order");
    seed_filtered_rule(
        &db,
        "s-order",
        "r",
        true,
        "[]",
        "",
        "",
        "2026-01-01 00:00:00 +0000 UTC",
        "/ask",
        "[]",
    );
    seed_task(&db, "active", "[]");
    link_rule(&db, "r", "t1");
    let handler = super::handler_with_scheduler(
        &db,
        "s-order",
        "xoxb-t",
        crate::native::schedule::runtime::detached(&db),
    );

    finish(handler(mention_from(
        "U9STRANGER",
        "<@U0BOT> no prefix here",
        "1700000000.000100",
        "s-order",
    )))
    .await;
    assert_eq!(dropped_events(&db), 1, "dropped as a sender");
    assert!(
        slack.calls().is_empty(),
        "the bot's id was never fetched: {:?}",
        slack.calls()
    );

    finish(handler(mention(
        "<@U0BOT> no prefix here",
        "1700000000.000200",
        "",
        "s-order",
    )))
    .await;
    set_api_base(None);

    assert_eq!(
        dropped_events(&db),
        1,
        "a listed sender failing the prefix is filtered, not counted"
    );
    assert_eq!(
        slack
            .calls()
            .iter()
            .map(|call| call.method.as_str())
            .collect::<Vec<_>>(),
        vec!["auth.test"],
        "the listed sender got as far as the filters, and no reply"
    );
    assert!(jobs(&db).is_empty());
}

/// A rule with no linked task has nowhere to count, and still drops: the listed
/// sender is answered as before, and an unlisted user's reply inside that same
/// thread, one Agento started, adds no turn and no message.
#[tokio::test]
async fn an_unlinked_rule_drops_an_unlisted_user_even_inside_its_own_thread() {
    if python3().is_none() {
        eprintln!("no python3; skipping");
        return;
    }
    let _base = api_base_lock().await;
    let slack = fake_slack().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = migrated(dir.path(), "s-plain");
    seed_rule(
        &db,
        "s-plain",
        "r",
        true,
        "[]",
        "",
        "",
        "2026-01-01 00:00:00 +0000 UTC",
    );
    // A task exists and the rule is not linked to it.
    seed_task(&db, "active", "[]");
    let cli = fake_cli(dir.path(), "answer {n}", "sess", false, 0);

    let _env = env_lock().lock().await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("AGENTO_CLAUDE_EXECUTABLE", &cli) };
    let handler = super::handler(&db, "s-plain", "xoxb-t");
    finish(handler(mention(
        "<@U0BOT> first",
        "1700000000.000100",
        "",
        "s-plain",
    )))
    .await;
    let mut reply = mention(
        "<@U0BOT> second",
        "1700000000.000300",
        "1700000000.000100",
        "s-plain",
    );
    reply.user = "U9STRANGER".to_string();
    finish(handler(reply)).await;
    // FIXME: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("AGENTO_CLAUDE_EXECUTABLE") };
    set_api_base(None);

    assert_eq!(
        slack.posted(),
        vec![("1700000000.000100".to_string(), "answer 1".to_string())],
        "the listed sender is answered, the stranger's reply is not"
    );
    let mapped = threads(&db);
    assert_eq!(mapped.len(), 1);
    assert_eq!(
        messages(&db, &mapped[0].1).len(),
        2,
        "the chat holds the one turn"
    );
    assert_eq!(dropped_events(&db), 0, "an unlinked rule counts nowhere");
}

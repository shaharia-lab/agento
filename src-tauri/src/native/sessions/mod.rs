//! The Claude sessions list, ported from `internal/claudesessions`.
//!
//! Two endpoints, deliberately separate on the Go side and kept separate here:
//! the page changes as the user scrolls, the facets change when the filter
//! changes, and folding them together would recompute a corpus-wide aggregate
//! on every scroll tick.
//!
//! ## The scan trigger
//!
//! On the Go side, **reading is what keeps the corpus fresh**:
//! `Cache.ensureFresh` runs on every read path — `ListPage` on a first page,
//! `Facets` always — and starts a background rescan when the TTL has expired,
//! the pricing catalog has moved, or the idle threshold has changed. Serving
//! these routes from Rust therefore removes the trigger, and nothing would say
//! so: transcripts would stop being re-read, a rate edit would never reach
//! stored costs, and the list would serve indefinitely stale figures.
//!
//! That decision used to be **delegated** to the sidecar through a cheap probe
//! request, so the rules stayed in the code that owned them. Since #289 the
//! shell owns the scan, so there is no such code to delegate to and the rules
//! are reimplemented in `native::scan::ensure_scan` — the TTL, the pricing
//! fingerprint and the idle threshold, the same three `ensureFresh` asks.
//!
//! `triggers_scan` below is the other half: *which* routes ask the question at
//! all. It is fire-and-forget either way — the page never waits, exactly as
//! `ListPage` never waits for the rescan it starts.

pub mod continue_chat;
pub mod corpus;
pub mod delete;
pub mod detail;
pub mod export;
pub mod journey;
pub mod page;
pub mod projects;
pub mod query;
pub mod summary;
pub mod update;

use axum::http::Method;

use crate::native::{Answer, Ctx, Endpoint, Request, db, gojson, settings};

/// The routes here that exist **only** in the desktop build (#711).
///
/// An owner of `parity/desktop_routes.json`, whose assertion is set equality
/// over the union of every owner's const — so this list and that file move
/// together or `the_desktop_only_routes_are_recorded_in_both_directions` fails.
/// Everything else this module claims came from Go and is recorded in
/// `read_routes.json` / `write_routes.json`.
pub const ROUTES: &[(&str, &str)] = &[
    ("DELETE", "/api/claude-sessions/{id}"),
    ("DELETE", "/api/claude-sessions"),
];

/// This module's entry in `native::ENDPOINTS`.
pub const ENDPOINT: Endpoint = Endpoint {
    name: "claude sessions",
    claims,
    serve,
};

/// The five reads this area owns.
///
/// `{id}` is matched last and only as a **single** segment, so it cannot
/// swallow `/facets`, `/projects`, `/insights/summary` (a different registry
/// entry) or `{id}/insights`. `/status` and `/refresh` are deliberately
/// absent — see [`serve`].
enum Route<'a> {
    List,
    Facets,
    Projects,
    Detail(&'a str),
    /// `GET /api/claude-sessions/{id}/journey` (#479) — the turn-segmented
    /// timeline. A sibling of the detail read rather than its own
    /// `native::ENDPOINTS` entry, for the reason every other route in this
    /// directory is: `journey.rs` is a submodule of the area that already
    /// claims the prefix, exactly as `detail.rs`, `update.rs` and
    /// `continue_chat.rs` are.
    Journey(&'a str),
    /// `POST /api/claude-sessions/{id}/continue` (#308) — the one write this
    /// area owns, and the only two-segment route under the prefix that is not
    /// somebody else's.
    Continue(&'a str),
}

fn route_of(path: &str) -> Option<Route<'_>> {
    match path {
        "/api/claude-sessions" => return Some(Route::List),
        "/api/claude-sessions/facets" => return Some(Route::Facets),
        "/api/claude-sessions/projects" => return Some(Route::Projects),
        _ => {}
    }
    let rest = path.strip_prefix("/api/claude-sessions/")?;
    if rest.is_empty() {
        return None;
    }
    if let Some(id) = rest.strip_suffix("/journey") {
        // Still one segment before the suffix, for the same reason `/continue`
        // insists on it.
        return (!id.is_empty() && !id.contains('/')).then_some(Route::Journey(id));
    }
    if let Some(id) = rest.strip_suffix("/continue") {
        // Still one segment before the suffix: `{id}/journey/continue` is not
        // this route, and neither is `/continue` on its own.
        return (!id.is_empty() && !id.contains('/')).then_some(Route::Continue(id));
    }
    if rest.contains('/') {
        return None;
    }
    // The remaining literal siblings are not session ids. `insights` cannot
    // appear here — `/insights/summary` has a slash and `{id}/insights` is two
    // segments — but `status` and `refresh` are single segments that would
    // otherwise be read as ids.
    if matches!(rest, "status" | "refresh") {
        return None;
    }
    Some(Route::Detail(rest))
}

fn claims(method: &Method, path: &str) -> bool {
    match route_of(path) {
        // The writes, each claimed for its own method only, so the wrong
        // pairing is unrouted.
        Some(Route::Continue(_)) => method == Method::POST,
        Some(Route::Detail(_)) => {
            method == Method::GET || method == Method::PATCH || method == Method::DELETE
        }
        // The bulk delete of expired sessions (#711) shares the list's path.
        Some(Route::List) => method == Method::GET || method == Method::DELETE,
        // Read-only, so no method shares this path — a `PATCH` on it stays
        // unrouted rather than reaching the rename write below.
        Some(Route::Journey(_)) => method == Method::GET,
        Some(_) => method == Method::GET,
        None => false,
    }
}

/// Answer one of the five reads, or one of the four writes.
///
/// **`/status` and `/refresh` are not here, and that is a decision rather than
/// an omission.** Both are about the *scan*, which since #289 the shell owns —
/// `/status` reports `scan_in_progress`, `files_done` and `files_total`, and
/// `/refresh` invalidates the markers and starts one. All of that is
/// `native/scan.rs`'s state, so both routes live there with it rather than
/// here with the reads that merely ask it to stay fresh.
fn serve(ctx: &Ctx, req: &Request) -> Result<Answer, String> {
    if let Some(Route::Continue(id)) = route_of(req.path) {
        return crate::native::writes::finish(continue_chat::continue_session(&ctx.db_path, id));
    }

    // `PATCH /api/claude-sessions/{id}` (#296) shares its path with the detail
    // read, so the method is what separates them.
    if req.method == Method::PATCH {
        return match route_of(req.path) {
            Some(Route::Detail(id)) => {
                crate::native::writes::finish(update::update(&ctx.db_path, id, req.body))
            }
            _ => Err(format!("PATCH {} is not ported", req.path)),
        };
    }

    // The two deletes of expired sessions (#711): one by id on the detail's
    // path, one by date on the list's.
    if req.method == Method::DELETE {
        return match route_of(req.path) {
            Some(Route::Detail(id)) => {
                crate::native::writes::finish(delete::delete_one(&ctx.db_path, id))
            }
            Some(Route::List) => {
                crate::native::writes::finish(delete::delete_before(&ctx.db_path, req.body))
            }
            _ => Err(format!("DELETE {} is not ported", req.path)),
        };
    }

    if let Some(Route::Journey(id)) = route_of(req.path) {
        return match journey::get(&ctx.db_path, id)? {
            // `handleGetClaudeSessionJourney`'s own 404: a session whose
            // transcript no config dir holds, and equally one that holds no
            // timestamped event to draw a timeline from.
            //
            // Unless the scanner stamped it expired (#709), which is a 410.
            None => missing(&ctx.db_path, id),
            Some(j) => Ok(Answer::json(
                gojson::to_vec(&j).map_err(|e| format!("encoding session journey: {e}"))?,
            )),
        };
    }

    if let Some(Route::Detail(id)) = route_of(req.path) {
        return match detail::get(&ctx.db_path, id)? {
            // `handleGetClaudeSession`'s own 404, answered here since #278 —
            // or the 410 of a transcript that expired (#709).
            None => missing(&ctx.db_path, id),
            Some(d) => Ok(Answer::json(
                gojson::to_vec(&d).map_err(|e| format!("encoding session detail: {e}"))?,
            )),
        };
    }

    if req.path == "/api/claude-sessions/projects" {
        let projects = projects::list(&ctx.db_path, projects::include_hidden(req.query))?;
        return Ok(Answer::json(
            gojson::to_vec(&projects).map_err(|e| format!("encoding claude projects: {e}"))?,
        ));
    }

    // `sessionQueryFromRequest`: a bad parameter is a 400 carrying the error's
    // own text, from both the list and the facets handler.
    let q = match query::SessionQuery::parse(req.query) {
        Ok(q) => q,
        Err(e) => return Answer::error(axum::http::StatusCode::BAD_REQUEST, &e),
    };
    let conn = db::open_read_only(&ctx.db_path)?;
    let data_settings = settings::load(&conn);

    let body = if req.path == "/api/claude-sessions" {
        // `handleListClaudeSessions`: `ErrCursorMismatch` is the one `ListPage`
        // error answered 400 with its own text; everything else is the
        // handler's generic 500.
        match page::list_page(&conn, &data_settings, &q) {
            Ok(page) => gojson::to_vec(&page).map_err(|e| format!("encoding session page: {e}"))?,
            Err(e) if e == query::ERR_CURSOR_MISMATCH => {
                return Answer::error(axum::http::StatusCode::BAD_REQUEST, &e);
            }
            Err(e) => {
                log::warn!("list claude sessions failed: {e}");
                return Answer::error(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    "failed to list sessions",
                );
            }
        }
    } else {
        match page::facets(&conn, &data_settings, &q) {
            Ok(facets) => {
                gojson::to_vec(&facets).map_err(|e| format!("encoding session facets: {e}"))?
            }
            Err(e) => {
                log::warn!("compute session facets failed: {e}");
                return Answer::error(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    "failed to compute facets",
                );
            }
        }
    };
    // Go's handler reaches the corpus through `Cache.List`, which calls
    // `ensureFresh` on the way past — so answering natively used to remove the
    // trigger, and the freshness probe existed to put it back by asking the
    // sidecar. Now that Rust owns the scan, this starts it directly.
    if triggers_scan(req.path, &q) {
        super::scan::ensure_scan(ctx.db_path.clone());
    }
    Ok(Answer::json(body))
}

/// What the detail and the journey answer when no transcript could be read:
/// `410` with the typed body for a session whose transcript expired, the
/// handlers' own `404` for everything else. See `detail::expiry`.
fn missing(db_path: &std::path::Path, session_id: &str) -> Result<Answer, String> {
    match detail::expiry(db_path, session_id)? {
        Some(at) => detail::gone(at),
        None => Answer::error(axum::http::StatusCode::NOT_FOUND, "session not found"),
    }
}

#[cfg(test)]
mod tests_db;

#[cfg(test)]
mod tests_expiry;

#[cfg(test)]
mod tests_gone;

#[cfg(test)]
mod tests_search;

/// Whether this route is one that would have triggered a rescan in Go.
///
/// A continuation — a request carrying a cursor — deliberately returns `false`,
/// matching `ListPage`: freshness is a property of the scroll, decided when it
/// starts, and re-deciding it per page would put four metadata queries behind
/// every scroll tick to reach a conclusion the first page already reached.
pub fn triggers_scan(path: &str, q: &query::SessionQuery) -> bool {
    match path {
        "/api/claude-sessions" => q.cursor.is_empty(),
        "/api/claude-sessions/facets" => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_first_page_scans_and_a_continuation_does_not() {
        let mut q = query::SessionQuery::default();
        assert!(triggers_scan("/api/claude-sessions", &q));

        q.cursor = "abc".into();
        assert!(!triggers_scan("/api/claude-sessions", &q));
    }

    #[test]
    fn facets_always_scan_since_go_always_checks() {
        let q = query::SessionQuery {
            cursor: "abc".into(),
            ..Default::default()
        };
        assert!(triggers_scan("/api/claude-sessions/facets", &q));
    }

    #[test]
    fn an_unrelated_route_never_scans() {
        let q = query::SessionQuery::default();
        assert!(!triggers_scan("/api/pricing/catalog", &q));
    }
}

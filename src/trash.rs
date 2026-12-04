//! Soft delete for events and tasks ("Delete" in the app, with Undo and a Deleted list).
//!
//! A row in `lifeui.deleted_items` (keyed by IRI) hides the item everywhere; removing the row restores it.
//! Nothing in `events` or `entities` is touched, so the append-only event history stays intact and an
//! import (which re-creates every import entity) cannot bring a deleted task back.

use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    domain::ID_BASE,
    store,
    util::{Reply, error_reply, json_reply, server_error},
};

/// SQL fragment: true when the event/entity row aliased `e` is deleted. Used by every read that must hide deleted items.
pub const IS_DELETED: &str = "EXISTS (SELECT 1 FROM lifeui.deleted_items d WHERE d.iri = e.iri)";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrashInput {
    pub action: String,
    pub iri: String,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    Delete,
    Restore,
}

/// Checks the request body: a known action and an identifier of this knowledge base.
pub fn validate(input: &TrashInput) -> Result<Action, &'static str> {
    let iri = &input.iri;
    if !iri.starts_with(ID_BASE) || iri.chars().count() > 300 || iri.chars().any(char::is_whitespace) {
        return Err("iri must be an item identifier of this knowledge base.");
    }
    match input.action.as_str() {
        "delete" => Ok(Action::Delete),
        "restore" => Ok(Action::Restore),
        _ => Err("action must be delete or restore."),
    }
}

/// `kind` is "event" or "task". Returns false when no such item exists (or it is an old version of an event).
pub async fn set_deleted(pool: &PgPool, kind: &str, iri: &str, action: &Action, ip: Option<&str>) -> Result<bool, sqlx::Error> {
    let exists_sql = if kind == "event" {
        "SELECT EXISTS (SELECT 1 FROM lifeui.events WHERE iri = $1 AND superseded_by IS NULL)"
    } else {
        "SELECT EXISTS (SELECT 1 FROM lifeui.entities WHERE iri = $1 AND class_iri LIKE '%#Task')"
    };
    let mut tx = pool.begin().await?;
    let exists: bool = sqlx::query_scalar(exists_sql).bind(iri).persistent(false).fetch_one(&mut *tx).await?;
    if !exists {
        tx.rollback().await?;
        return Ok(false);
    }
    let (sql, audit) = match action {
        Action::Delete => ("INSERT INTO lifeui.deleted_items (iri, kind) VALUES ($1, $2) ON CONFLICT (iri) DO NOTHING", "item_delete"),
        Action::Restore => ("DELETE FROM lifeui.deleted_items WHERE iri = $1 AND kind = $2", "item_restore"),
    };
    let changed = sqlx::query(sql).bind(iri).bind(kind).persistent(false).execute(&mut *tx).await?.rows_affected();
    if changed == 1 {
        store::audit_in(&mut tx, audit, Some(iri), ip, json!({ "kind": kind })).await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// The shared POST handler of /api/events and /api/entities for the delete/restore actions.
pub async fn handle(pool: &PgPool, kind: &str, body: Value, ip: Option<&str>) -> Reply {
    let input: TrashInput = match serde_json::from_value(body) {
        Ok(input) => input,
        Err(_) => return error_reply(400, "Request body must be {\"action\": \"delete\" | \"restore\", \"iri\": ...}."),
    };
    let action = match validate(&input) {
        Ok(action) => action,
        Err(message) => return error_reply(400, message),
    };
    match set_deleted(pool, kind, &input.iri, &action, ip).await {
        Ok(true) => json_reply(200, json!({ "ok": true, "iri": input.iri, "deleted": action == Action::Delete })),
        Ok(false) => error_reply(404, "No such item."),
        Err(e) => server_error("item delete", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(action: &str, iri: &str) -> TrashInput {
        TrashInput { action: action.into(), iri: iri.into() }
    }

    #[test]
    fn accepts_delete_and_restore_of_our_identifiers() {
        let iri = format!("{ID_BASE}event-1");
        assert_eq!(validate(&input("delete", &iri)), Ok(Action::Delete));
        assert_eq!(validate(&input("restore", &iri)), Ok(Action::Restore));
    }

    #[test]
    fn refuses_other_actions_and_foreign_or_odd_identifiers() {
        let iri = format!("{ID_BASE}x");
        assert!(validate(&input("purge", &iri)).is_err());
        assert!(validate(&input("delete", "https://evil.example/x")).is_err());
        assert!(validate(&input("delete", &format!("{ID_BASE}a b"))).is_err());
        assert!(validate(&input("delete", &format!("{ID_BASE}{}", "a".repeat(300)))).is_err());
    }
}

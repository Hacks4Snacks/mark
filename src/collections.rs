use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Result, bail};
use chrono::{NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::config::{
    Config, MAX_COLLECTION_FILTER_CHARS, MAX_COLLECTION_QUERY_CHARS, MAX_COLLECTION_TAGS,
    MAX_TAG_CHARS,
};
use crate::db::Db;
use crate::render::html_escape;
use crate::repositories::collections as repo;
use crate::search::{SearchService, SessionScope, has_quoted_phrase};
use crate::visibility;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q: Option<String>,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_to: Option<String>,
    #[serde(default = "default_sort")]
    pub sort: String,
}

fn default_mode() -> String {
    "hybrid".into()
}

fn default_sort() -> String {
    "recent".into()
}

impl CollectionRule {
    pub fn validate_and_normalize(mut self) -> Result<Option<Self>> {
        self.q = self
            .q
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.repo = self
            .repo
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.source = self
            .source
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.date_from = self
            .date_from
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.date_to = self
            .date_to
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if let Some(ref q) = self.q
            && q.chars().count() > MAX_COLLECTION_QUERY_CHARS
        {
            bail!("query exceeds maximum length");
        }
        if !matches!(self.mode.as_str(), "hybrid" | "semantic" | "keyword") {
            bail!("invalid search mode: {}", self.mode);
        }
        if !matches!(self.sort.as_str(), "recent" | "oldest" | "turns" | "title") {
            bail!("invalid sort: {}", self.sort);
        }
        for (label, val) in [("repo", &self.repo), ("source", &self.source)] {
            if let Some(v) = val
                && v.chars().count() > MAX_COLLECTION_FILTER_CHARS
            {
                bail!("{label} filter exceeds maximum length");
            }
        }
        if self.tags.len() > MAX_COLLECTION_TAGS {
            bail!("too many tags in rule");
        }
        let mut norm_tags = Vec::new();
        for raw in self.tags {
            let tag = raw
                .trim()
                .to_lowercase()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if tag.is_empty() {
                continue;
            }
            if tag.chars().count() > MAX_TAG_CHARS {
                bail!("topics must be at most {MAX_TAG_CHARS} characters");
            }
            if !norm_tags.contains(&tag) {
                norm_tags.push(tag);
            }
        }
        self.tags = norm_tags;

        let df = match &self.date_from {
            Some(s) => Some(
                NaiveDate::parse_from_str(s, "%Y-%m-%d")
                    .map_err(|_| anyhow::anyhow!("invalid date_from"))?,
            ),
            None => None,
        };
        let dt = match &self.date_to {
            Some(s) => Some(
                NaiveDate::parse_from_str(s, "%Y-%m-%d")
                    .map_err(|_| anyhow::anyhow!("invalid date_to"))?,
            ),
            None => None,
        };
        if let (Some(a), Some(b)) = (df, dt)
            && a > b
        {
            bail!("date_from must not be after date_to");
        }

        let is_empty = self.q.is_none()
            && self.repo.is_none()
            && self.source.is_none()
            && self.tags.is_empty()
            && self.date_from.is_none()
            && self.date_to.is_none();
        if is_empty { Ok(None) } else { Ok(Some(self)) }
    }
}

pub struct ParsedRule {
    pub rule: Option<CollectionRule>,
    pub error: Option<String>,
}

pub fn parse_rule_value(raw: Option<&Value>) -> ParsedRule {
    let Some(val) = raw.filter(|v| !v.is_null()) else {
        return ParsedRule {
            rule: None,
            error: None,
        };
    };
    let parsed_val: Value = match val {
        Value::String(s) => {
            if s.trim().is_empty() {
                return ParsedRule {
                    rule: None,
                    error: None,
                };
            }
            match serde_json::from_str(s) {
                Ok(v) => v,
                Err(e) => {
                    return ParsedRule {
                        rule: None,
                        error: Some(format!("invalid rule JSON: {e}")),
                    };
                }
            }
        }
        other => other.clone(),
    };
    let Some(mut obj) = parsed_val.as_object().cloned() else {
        return ParsedRule {
            rule: None,
            error: Some("collection rule must be an object".into()),
        };
    };
    // Strip legacy client-owned limit field.
    obj.remove("limit");
    match serde_json::from_value::<CollectionRule>(Value::Object(obj)) {
        Ok(rule) => match rule.validate_and_normalize() {
            Ok(norm) => ParsedRule {
                rule: norm,
                error: None,
            },
            Err(e) => ParsedRule {
                rule: None,
                error: Some(format!("invalid collection rule: {e}")),
            },
        },
        Err(e) => ParsedRule {
            rule: None,
            error: Some(format!("invalid collection rule: {e}")),
        },
    }
}

pub struct Resolution {
    pub ids: HashSet<String>,
    pub policy: Value,
    pub rule: Option<CollectionRule>,
    pub error: Option<String>,
}

pub struct CollectionsService {
    cfg: Config,
    db: Db,
    search: Arc<SearchService>,
}

impl CollectionsService {
    pub fn new(cfg: Config, db: Db, search: Arc<SearchService>) -> Self {
        Self { cfg, db, search }
    }

    fn rule_resolution(&self, rule: &CollectionRule) -> Result<(HashSet<String>, Value)> {
        let scope = SessionScope {
            repo: rule.repo.clone(),
            source: rule.source.clone(),
            tags: rule.tags.clone(),
            date_from: rule.date_from.clone(),
            date_to: rule.date_to.clone(),
            only_ids: None,
            only_hidden: false,
        };
        let q = rule.q.as_deref().unwrap_or("").trim();
        if q.is_empty() {
            return Ok((
                self.search.scoped_session_ids(&scope)?,
                json!({"kind": "complete", "cap": Value::Null, "truncated": false}),
            ));
        }
        if rule.mode == "keyword" || has_quoted_phrase(q) {
            return Ok((
                self.search.keyword_session_ids(q, &scope)?,
                json!({"kind": "complete", "cap": Value::Null, "truncated": false}),
            ));
        }
        let cap = self.cfg.collection_ranked_limit;
        let (ids, truncated) = self.search.ranked_session_ids(q, &rule.mode, cap, &scope)?;
        Ok((
            ids.into_iter().collect(),
            json!({
                "kind": "ranked",
                "cap": cap,
                "truncated": truncated,
            }),
        ))
    }

    fn manual_members(&self, cid: &str) -> Result<(HashSet<String>, HashSet<String>)> {
        let mut includes = HashSet::new();
        let mut excludes = HashSet::new();
        for (sid, state) in repo::member_states(&self.db, cid)? {
            if state == "exclude" {
                excludes.insert(sid);
            } else {
                includes.insert(sid);
            }
        }
        Ok((includes, excludes))
    }

    fn resolve_row(&self, row: &Value) -> Result<Resolution> {
        self.resolve_membership(
            row.get("id").and_then(Value::as_str),
            parse_rule_value(row.get("rule")),
            None,
        )
    }

    pub(crate) fn resolve_membership(
        &self,
        cid: Option<&str>,
        parsed: ParsedRule,
        pending_session: Option<String>,
    ) -> Result<Resolution> {
        let (mut includes, excludes) = cid
            .map(|id| self.manual_members(id))
            .transpose()?
            .unwrap_or_default();
        includes.extend(pending_session);
        let (mut ids, policy) = match &parsed.rule {
            Some(r) => self.rule_resolution(r)?,
            None => (
                HashSet::new(),
                json!({
                    "kind": if parsed.error.is_some() { "invalid" } else { "manual" },
                    "cap": Value::Null,
                    "truncated": false,
                }),
            ),
        };
        for id in includes {
            ids.insert(id);
        }
        for id in excludes {
            ids.remove(&id);
        }
        let conn = self.db.conn()?;
        let visible = visibility::filter_visible(&conn, &self.cfg, ids.iter().map(String::as_str))?;
        Ok(Resolution {
            ids: visible,
            policy,
            rule: parsed.rule,
            error: parsed.error,
        })
    }

    pub fn resolution(&self, cid: &str) -> Result<Resolution> {
        let Some(row) = repo::get_row(&self.db, cid)? else {
            return Ok(Resolution {
                ids: HashSet::new(),
                policy: json!({"kind": "manual", "cap": Value::Null, "truncated": false}),
                rule: None,
                error: None,
            });
        };
        self.resolve_row(&row)
    }

    pub fn resolve_member_ids(&self, row: &Value) -> Result<HashSet<String>> {
        Ok(self.resolve_row(row)?.ids)
    }

    pub fn list_collections(&self) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        for mut r in repo::list_rows(&self.db)? {
            let resolved = self.resolve_row(&r)?;
            if let Some(obj) = r.as_object_mut() {
                obj.insert(
                    "rule".into(),
                    resolved
                        .rule
                        .as_ref()
                        .and_then(|ru| serde_json::to_value(ru).ok())
                        .unwrap_or(Value::Null),
                );
                obj.insert(
                    "rule_error".into(),
                    resolved.error.map(Value::String).unwrap_or(Value::Null),
                );
                obj.insert("membership_policy".into(), resolved.policy);
                let pinned = obj.get("pinned").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
                obj.insert("pinned".into(), Value::Bool(pinned));
                obj.insert("count".into(), json!(resolved.ids.len()));
            }
            out.push(r);
        }
        Ok(out)
    }

    pub fn get_collection(&self, cid: &str) -> Result<Option<Value>> {
        let Some(mut c) = repo::get_row(&self.db, cid)? else {
            return Ok(None);
        };
        let parsed = parse_rule_value(c.get("rule"));
        if let Some(obj) = c.as_object_mut() {
            obj.insert(
                "rule".into(),
                parsed
                    .rule
                    .as_ref()
                    .and_then(|ru| serde_json::to_value(ru).ok())
                    .unwrap_or(Value::Null),
            );
            obj.insert(
                "rule_error".into(),
                parsed.error.map(Value::String).unwrap_or(Value::Null),
            );
            let pinned = obj.get("pinned").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
            obj.insert("pinned".into(), Value::Bool(pinned));
        }
        Ok(Some(c))
    }

    pub fn create(
        &self,
        name: &str,
        description: Option<&str>,
        icon: Option<&str>,
        color: Option<&str>,
        rule: Option<CollectionRule>,
        pinned: bool,
    ) -> Result<String> {
        let cid = Uuid::new_v4().simple().to_string();
        let norm_rule = match rule {
            Some(r) => r.validate_and_normalize()?,
            None => None,
        };
        let rule_json = norm_rule
            .as_ref()
            .and_then(|r| serde_json::to_string(r).ok());
        let title = {
            let t = name.trim();
            if t.is_empty() {
                "Untitled collection"
            } else {
                t
            }
        };
        let now = Utc::now().to_rfc3339();
        repo::insert(
            &self.db,
            &cid,
            title,
            description,
            icon,
            color,
            rule_json.as_deref(),
            if pinned { 1 } else { 0 },
            &now,
        )?;
        Ok(cid)
    }

    pub fn update(&self, cid: &str, fields: Vec<(String, rusqlite::types::Value)>) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        repo::update(&self.db, cid, &fields, &now)
    }

    pub fn delete(&self, cid: &str) -> Result<bool> {
        repo::delete(&self.db, cid)
    }

    pub fn set_member(&self, cid: &str, session_id: &str, state: &str) -> Result<()> {
        let st = if state == "exclude" {
            "exclude"
        } else {
            "include"
        };
        let now = Utc::now().to_rfc3339();
        repo::set_member(&self.db, cid, session_id, st, &now)
    }

    pub fn remove_member(&self, cid: &str, session_id: &str) -> Result<()> {
        let has_rule = self
            .get_collection(cid)?
            .and_then(|c| c.get("rule").cloned())
            .is_some_and(|v| !v.is_null());
        if has_rule {
            return self.set_member(cid, session_id, "exclude");
        }
        let now = Utc::now().to_rfc3339();
        repo::delete_member(&self.db, cid, session_id, &now)
    }

    pub fn collections_for_session(&self, session_id: &str) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        for row in repo::list_rows(&self.db)? {
            let cid = row.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let parsed = parse_rule_value(row.get("rule"));
            let (includes, excludes) = self.manual_members(cid)?;
            let mut member_ids = match &parsed.rule {
                Some(r) => self.rule_resolution(r)?.0,
                None => HashSet::new(),
            };
            for id in &includes {
                member_ids.insert(id.clone());
            }
            for id in &excludes {
                member_ids.remove(id);
            }
            out.push(json!({
                "id": cid,
                "name": row.get("name").cloned().unwrap_or(Value::Null),
                "icon": row.get("icon").cloned().unwrap_or(Value::Null),
                "color": row.get("color").cloned().unwrap_or(Value::Null),
                "member": member_ids.contains(session_id),
                "manual_include": includes.contains(session_id),
                "manual_exclude": excludes.contains(session_id),
            }));
        }
        Ok(out)
    }

    pub fn member_cards(
        &self,
        ids: &HashSet<String>,
        offset: usize,
        limit: Option<usize>,
        sort: &str,
    ) -> Result<Vec<Value>> {
        let id_vec: Vec<String> = ids.iter().cloned().collect();
        let mut rows = repo::session_rows(&self.db, &id_vec, offset, limit, sort)?;
        let conn = self.db.conn()?;
        self.search.attach_tags(&conn, &mut rows)?;
        for r in &mut rows {
            if let Some(obj) = r.as_object_mut() {
                obj.insert("score".into(), Value::Null);
                let summary: String = obj
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .chars()
                    .take(240)
                    .collect();
                obj.insert("snippet".into(), Value::String(html_escape(&summary)));
            }
        }
        Ok(rows)
    }

    pub fn overview_for_ids(&self, ids: &HashSet<String>) -> Result<Value> {
        if ids.is_empty() {
            return Ok(json!({
                "totals": {
                    "sessions": 0,
                    "cost": 0.0,
                    "premium": 0,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "duration": 0,
                    "files": 0,
                },
                "date_min": Value::Null,
                "date_max": Value::Null,
                "by_source": [],
                "topics": [],
                "by_day": [],
            }));
        }
        let id_vec: Vec<String> = ids.iter().cloned().collect();
        repo::member_aggregates(&self.db, &id_vec)
    }
}

//! Azure DevOps.
//!
//! Reads work items in a configured area and pushes status back. It never
//! creates or deletes anything — DAG-do is a layer over the tracker, not a
//! second copy of it.
//!
//! Three REST endpoints are involved: `wiql` to discover ids, `workitemsbatch`
//! to fetch them in one call, and `workitems/{id}` to patch a state.

mod map;

pub use map::{parse_batch, work_item_from_json};

use dagdo_config::Azure;
use dagdo_creds::Secret;
use dagdo_model::Status;
use dagdo_sync::{Integration, RemoteItem, SyncError};

/// Environment variables checked when nothing has been saved in the app.
pub const ENV_VARS: &[&str] = &["CF_AZURE_DEVOPS_PAT", "AZURE_DEVOPS_EXT_PAT", "AZURE_DEVOPS_PAT"];

/// The account name this integration stores its token under.
pub const CREDENTIAL: &str = "azure-devops";

/// `workitemsbatch` refuses more than 200 ids at a time.
const BATCH: usize = 200;

pub struct Ado {
    config: Azure,
    token: String,
}

impl Ado {
    pub fn new(config: Azure, secret: &Secret) -> Self {
        Self {
            config: config.clone(),
            token: secret.value.clone(),
        }
    }

    fn fail(&self, detail: impl std::fmt::Display) -> SyncError {
        SyncError::Provider {
            provider: "ado".into(),
            detail: detail.to_string(),
        }
    }

    fn base_url(&self) -> String {
        format!(
            "https://dev.azure.com/{}/{}/_apis",
            self.config.organization, self.config.project
        )
    }

    /// Where a person opens this project in a browser.
    ///
    /// Distinct from [`Self::base_url`], which is the REST root: the web UI
    /// lives at the same prefix without `_apis`. Spaces are the only character
    /// worth escaping here — ADO project names allow them, and everything else
    /// it permits is already URL-safe.
    fn browse_base(&self) -> String {
        format!(
            "https://dev.azure.com/{}/{}",
            self.config.organization.replace(' ', "%20"),
            self.config.project.replace(' ', "%20"),
        )
    }

    /// PAT auth is HTTP basic with an empty username.
    fn authorization(&self) -> String {
        use std::fmt::Write;
        let raw = format!(":{}", self.token);
        // Base64 without pulling in a crate for one header.
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let bytes = raw.as_bytes();
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
            let _ = write!(out, "{}", ALPHABET[(n >> 18 & 63) as usize] as char);
            let _ = write!(out, "{}", ALPHABET[(n >> 12 & 63) as usize] as char);
            out.push(if chunk.len() > 1 {
                ALPHABET[(n >> 6 & 63) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                ALPHABET[(n & 63) as usize] as char
            } else {
                '='
            });
        }
        format!("Basic {out}")
    }

    fn post(&self, url: &str, body: serde_json::Value) -> Result<serde_json::Value, SyncError> {
        ureq::post(url)
            .header("Authorization", &self.authorization())
            .header("Content-Type", "application/json")
            .send_json(body)
            .map_err(|e| self.fail(describe(e)))?
            .body_mut()
            .read_json()
            .map_err(|e| self.fail(e))
    }

    /// Ids in the configured area.
    fn discover(&self) -> Result<Vec<u32>, SyncError> {
        let body = serde_json::json!({ "query": self.config.discovery_query() });
        let response = self.post(&format!("{}/wit/wiql?api-version=7.1", self.base_url()), body)?;

        Ok(response["workItems"]
            .as_array()
            .map(|items| items.iter().filter_map(|i| i["id"].as_u64()).map(|i| i as u32).collect())
            .unwrap_or_default())
    }
}

impl Integration for Ado {
    fn provider(&self) -> &str {
        "ado"
    }

    fn parent_path(&self) -> &str {
        &self.config.parent
    }

    fn fetch(&self, known: &[String]) -> Result<Vec<RemoteItem>, SyncError> {
        let mut ids = self.discover()?;

        // Anything already tracked is fetched too, whatever its state. Without
        // this, closing an item upstream drops it from the query and looks
        // exactly like deletion — taking local structure with it.
        ids.extend(known.iter().filter_map(|k| k.parse::<u32>().ok()));
        ids.sort_unstable();
        ids.dedup();

        let mut items = Vec::new();
        for chunk in ids.chunks(BATCH) {
            let body = serde_json::json!({
                "ids": chunk,
                "$expand": "relations",
                // Without this the whole call fails if any single id has been
                // deleted upstream.
                "errorPolicy": "omit",
            });
            let response = self.post(
                &format!("{}/wit/workitemsbatch?api-version=7.1", self.base_url()),
                body,
            )?;
            items.extend(parse_batch(
                &response,
                &self.config.states,
                &self.config.title_prefix,
                &self.browse_base(),
            ));
        }
        Ok(items)
    }

    fn push_status(&self, key: &str, status: Status) -> Result<(), SyncError> {
        let Some(state) = self.config.states.state_for(status) else {
            // No agreed vocabulary for "abandoned"; writing a guess could be
            // rejected by the project or mean something else entirely.
            return Ok(());
        };

        let url = format!("{}/wit/workitems/{key}?api-version=7.1", self.base_url());
        let body = serde_json::json!([
            { "op": "add", "path": "/fields/System.State", "value": state }
        ]);

        ureq::patch(&url)
            .header("Authorization", &self.authorization())
            .header("Content-Type", "application/json-patch+json")
            .send_json(body)
            .map_err(|e| self.fail(format!("setting #{key} to {state}: {}", describe(e))))?;
        Ok(())
    }
}

/// ureq's transport errors say little on their own; an HTTP status is the part
/// worth reading.
fn describe(error: ureq::Error) -> String {
    match error {
        ureq::Error::StatusCode(code) => match code {
            401 | 203 => format!("HTTP {code} — the token was rejected (expired, or wrong scopes)"),
            404 => format!("HTTP {code} — organization, project or item not found"),
            _ => format!("HTTP {code}"),
        },
        other => other.to_string(),
    }
}

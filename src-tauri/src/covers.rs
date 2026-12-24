use crate::scan::normalize_alnum;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

pub struct CoverCache {
    client: OnceLock<reqwest::Client>,
    cache: Mutex<Option<HashMap<String, Option<String>>>>,
}

impl CoverCache {
    pub fn new() -> Self {
        Self {
            client: OnceLock::new(),
            cache: Mutex::new(None),
        }
    }

    pub async fn get_cover(
        &self,
        app_data_dir: &Path,
        name: String,
        steam_appid: Option<u32>,
    ) -> Option<String> {
        let norm = if steam_appid.is_none() {
            normalize_alnum(&name)
        } else {
            String::new()
        };
        let key = match steam_appid {
            Some(id) => format!("appid:{id}"),
            None if norm.is_empty() => return None,
            None => format!("name:{norm}"),
        };

        // Drop lock before any network await.
        {
            let mut guard = self.cache.lock().ok()?;
            let map = guard.get_or_insert_with(|| {
                fs::read_to_string(app_data_dir.join("covers.json"))
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default()
            });
            if let Some(cached) = map.get(&key) {
                return cached.clone();
            }
        }

        let resolved = match steam_appid {
            Some(id) => Some(steam_cover_url(id)),
            None => self.lookup_steam_store(&name, &norm).await,
        };

        let serialized = {
            let mut guard = self.cache.lock().ok()?;
            let map = guard.get_or_insert_with(HashMap::new);
            map.insert(key, resolved.clone());
            serde_json::to_string_pretty(map).ok()
        };
        if let Some(json) = serialized {
            let _ = fs::create_dir_all(app_data_dir);
            let _ = fs::write(app_data_dir.join("covers.json"), json);
        }

        resolved
    }

    async fn lookup_steam_store(&self, name: &str, norm_query: &str) -> Option<String> {
        // Built on the first real network lookup, so cached startups never set up TLS.
        let client = self.client.get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(8))
                .build()
                .expect("failed to build reqwest client")
        });
        let resp = client
            .get("https://store.steampowered.com/api/storesearch/")
            .query(&[("term", name), ("l", "english"), ("cc", "US")])
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }

        let body: serde_json::Value = resp.json().await.ok()?;
        let first = body["items"].as_array()?.first()?;
        let id = u32::try_from(first["id"].as_u64()?).ok()?;
        let norm_result = normalize_alnum(first["name"].as_str()?);

        if !norm_result.is_empty()
            && (norm_result == norm_query
                || norm_result.starts_with(norm_query)
                || norm_query.starts_with(&norm_result))
        {
            Some(steam_cover_url(id))
        } else {
            None
        }
    }
}

fn steam_cover_url(appid: u32) -> String {
    format!("https://cdn.cloudflare.steamstatic.com/steam/apps/{appid}/library_600x900.jpg")
}

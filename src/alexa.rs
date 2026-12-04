use crate::browser::BrowserClient;
use crate::config::AppConfig;
use crate::cookies::{
    check_session_cookies, cookie_header, serialize_cookies, CookieSessionHealth, RawCookie,
};
use crate::metrics::MetricsRegistry;
use crate::throttle::Throttler;
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use reqwest::{Client, Method};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use tracing::{info, warn};

/// Mobile Alexa-app user agent. The reverse-engineered endpoints are the ones
/// used by the iPhone Alexa app, and Amazon expects this fingerprint.
const MOBILE_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 13_5_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148 PitanguiBridge/2.2.345247.0-[HARDWARE=iPhone10_4][SOFTWARE=13.5.1]";

/// HTTP statuses worth retrying (rate limiting / temporary unavailability).
const RETRYABLE_STATUSES: [u16; 2] = [429, 503];

/// A single Alexa shopping list item. Unknown fields are preserved so the item
/// can be sent back verbatim on update/delete.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShoppingItem {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub completed: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The Alexa shopping list (and a few derived counters).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShoppingList {
    pub list_id: Option<String>,
    pub items: Vec<ShoppingItem>,
    pub total_count: usize,
    pub active_count: usize,
    pub completed_count: usize,
}

/// Filter applied when reading the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemStatus {
    All,
    Active,
    Completed,
}

impl ItemStatus {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "active" | "incomplete" | "todo" => Self::Active,
            "completed" | "done" => Self::Completed,
            _ => Self::All,
        }
    }
}

impl ShoppingList {
    fn from_items(list_id: Option<String>, items: Vec<ShoppingItem>) -> Self {
        let active_count = items.iter().filter(|item| !item.completed).count();
        let completed_count = items.len() - active_count;
        Self {
            list_id,
            total_count: items.len(),
            active_count,
            completed_count,
            items,
        }
    }

    /// Items matching the requested status, preserving the list order.
    pub fn filtered(&self, status: ItemStatus) -> Vec<ShoppingItem> {
        self.items
            .iter()
            .filter(|item| match status {
                ItemStatus::All => true,
                ItemStatus::Active => !item.completed,
                ItemStatus::Completed => item.completed,
            })
            .cloned()
            .collect()
    }
}

/// Cookies read from the live browser session.
#[derive(Debug, Clone, Serialize)]
pub struct CookieExport {
    pub count: usize,
    pub saved_to: Option<String>,
    pub cookies: Vec<RawCookie>,
}

/// Amazon session readiness state reported by `/ready`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionReadiness {
    Ready { cookie_count: usize },
    Missing,
    Expired { expired_names: Vec<String> },
    Unauthorized,
}

impl SessionReadiness {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

/// Client for the reverse-engineered Alexa shopping list API.
pub struct AlexaClient {
    config: AppConfig,
    http: Client,
    browser_client: BrowserClient,
    throttler: Arc<Throttler>,
    list_id: Mutex<Option<String>>,
    cookies: Arc<Mutex<Vec<RawCookie>>>,
    session_invalid: Arc<AtomicBool>,
    metrics: Arc<MetricsRegistry>,
}

impl AlexaClient {
    pub fn new(
        config: AppConfig,
        browser_client: BrowserClient,
        metrics: Arc<MetricsRegistry>,
    ) -> Self {
        let http = Client::builder()
            .user_agent(MOBILE_UA)
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .expect("failed to build the HTTP client");
        let throttler = Arc::new(Throttler::new(
            config.min_interval_ms,
            config.jitter_ms,
            config.max_retries,
            config.backoff_base_ms,
        ));
        let cookies = Arc::new(Mutex::new(config.alexa_cookies.clone()));
        Self {
            config,
            http,
            browser_client,
            throttler,
            list_id: Mutex::new(None),
            cookies,
            session_invalid: Arc::new(AtomicBool::new(false)),
            metrics,
        }
    }

    pub fn allow_cookie_export(&self) -> bool {
        self.config.allow_cookie_export
    }

    /// Evaluates whether the in-memory Amazon session is present, unexpired, and not rejected.
    pub async fn session_status(&self) -> SessionReadiness {
        if self.session_invalid.load(Ordering::Relaxed) {
            self.metrics.set_session_ready(false);
            return SessionReadiness::Unauthorized;
        }
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let cookies = self.cookies.lock().await;
        let status = match check_session_cookies(&cookies, now_secs) {
            CookieSessionHealth::Missing => SessionReadiness::Missing,
            CookieSessionHealth::Expired { expired_names } => {
                SessionReadiness::Expired { expired_names }
            }
            CookieSessionHealth::Valid { count } => SessionReadiness::Ready {
                cookie_count: count,
            },
        };
        self.metrics.set_session_ready(status.is_ready());
        status
    }

    // ---- Reads -------------------------------------------------------------

    /// Fetches the whole shopping list.
    pub async fn get_shopping_list(&self) -> Result<ShoppingList> {
        let url = format!(
            "{}/alexashoppinglists/api/getlistitems",
            self.config.amazon_origin()
        );
        let value = self.request(Method::GET, &url, None).await?;
        let (list_id, items) = parse_list_response(&value)?;

        if let Some(id) = &list_id {
            *self.list_id.lock().await = Some(id.clone());
        }
        let list = ShoppingList::from_items(list_id, items);
        info!(
            "Alexa shopping list: {} item(s) ({} active, {} completed)",
            list.total_count, list.active_count, list.completed_count
        );
        Ok(list)
    }

    // ---- Mutations ---------------------------------------------------------

    /// Adds an item to the shopping list.
    pub async fn add_item(&self, value: &str) -> Result<()> {
        let value = value.trim();
        if value.is_empty() {
            bail!("The item name must not be empty");
        }
        let list_id = self.resolve_list_id().await?;
        // The endpoint expects the URL-encoded base64 of the list id.
        let encoded = urlencoding::encode(&STANDARD.encode(list_id.as_bytes())).to_string();
        let url = format!(
            "{}/alexashoppinglists/api/addlistitem/{}",
            self.config.amazon_origin(),
            encoded
        );
        let payload = json!({ "value": value, "type": "TASK" });
        self.request(Method::POST, &url, Some(payload)).await?;
        info!("Added '{value}' to the Alexa shopping list");
        Ok(())
    }

    /// Marks (or unmarks) an item as completed. The reference accepts either the
    /// item id or its exact name.
    pub async fn complete_item(&self, item_ref: &str, completed: bool) -> Result<ShoppingItem> {
        let list = self.get_shopping_list().await?;
        let item = find_item(&list.items, item_ref)?;

        let mut payload = serde_json::to_value(item)?;
        if let Some(object) = payload.as_object_mut() {
            object.insert("completed".to_string(), json!(completed));
        }

        let url = format!(
            "{}/alexashoppinglists/api/updatelistitem",
            self.config.amazon_origin()
        );
        self.request(Method::PUT, &url, Some(payload)).await?;
        info!(
            "{} '{}' on the Alexa shopping list",
            if completed { "Completed" } else { "Reopened" },
            item.value
        );
        Ok(item.clone())
    }

    /// Deletes an item from the shopping list.
    pub async fn delete_item(&self, item_ref: &str) -> Result<ShoppingItem> {
        let list = self.get_shopping_list().await?;
        let item = find_item(&list.items, item_ref)?;
        let payload = serde_json::to_value(item)?;

        let url = format!(
            "{}/alexashoppinglists/api/deletelistitem",
            self.config.amazon_origin()
        );
        self.request(Method::DELETE, &url, Some(payload)).await?;
        info!("Deleted '{}' from the Alexa shopping list", item.value);
        Ok(item.clone())
    }

    /// Broadcasts a voice announcement to Alexa devices via the Alexa behaviors API.
    pub async fn announce(
        &self,
        message: &str,
        title: Option<&str>,
        locale: Option<&str>,
    ) -> Result<()> {
        let message = message.trim();
        if message.is_empty() {
            bail!("The announcement message must not be empty");
        }
        let title = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Alerte Iris");
        let locale = locale
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("fr-FR");
        let alexa_origin = self.config.amazon_origin().replace("://www.", "://alexa.");
        let url = format!("{alexa_origin}/api/behaviors/preview");
        let payload = build_announce_payload(message, title, locale)?;
        self.request(Method::POST, &url, Some(payload)).await?;
        info!(
            event = "alexa_announce_sent",
            locale = %locale,
            title = %title,
            "Sent Alexa announcement"
        );
        Ok(())
    }

    // ---- Cookies -----------------------------------------------------------

    /// Reads the Amazon cookies from the live browser session, optionally
    /// persisting them in the export format used by config/alexa-cookies.json.
    pub async fn export_cookies(&self, save: bool) -> Result<CookieExport> {
        let origin = self.config.amazon_origin();
        let current_cookies = self.cookies.lock().await.clone();
        let session = if self.config.inject_cookies && !current_cookies.is_empty() {
            self.browser_client
                .ensure_page_with_cookies(&origin, &current_cookies)
                .await?
        } else {
            self.browser_client.ensure_page(&origin).await?
        };

        let cookies = self.browser_client.get_cookies(&session).await?;

        // Update live in-memory cookies so subsequent requests immediately use them.
        if !cookies.is_empty() {
            let mut guard = self.cookies.lock().await;
            *guard = cookies.clone();
            self.session_invalid.store(false, Ordering::Relaxed);
            self.metrics.set_session_ready(true);
            info!(
                "Updated in-memory Amazon session with {} cookie(s)",
                cookies.len()
            );
        }

        let saved_to = if save {
            let json = serialize_cookies(&cookies)?;
            let save_path = &self.config.cookies_output_path;
            if let Some(parent) = save_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!(
                        "Could not create cookie output directory {}",
                        parent.display()
                    )
                })?;
            }

            std::fs::write(save_path, json)
                .with_context(|| format!("Could not write cookies to {}", save_path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let perms = std::fs::Permissions::from_mode(0o600);
                std::fs::set_permissions(save_path, perms).with_context(|| {
                    format!("Could not restrict permissions on {}", save_path.display())
                })?;
            }
            info!(
                "Saved {} Amazon cookies to {}",
                cookies.len(),
                save_path.display()
            );
            Some(save_path.display().to_string())
        } else {
            None
        };

        Ok(CookieExport {
            count: cookies.len(),
            saved_to,
            cookies,
        })
    }

    // ---- Internals ---------------------------------------------------------

    async fn resolve_list_id(&self) -> Result<String> {
        if let Some(id) = &self.config.alexa_list_id {
            return Ok(id.clone());
        }
        if let Some(id) = self.list_id.lock().await.clone() {
            return Ok(id);
        }
        let list = self.get_shopping_list().await?;
        if let Some(id) = list.list_id {
            return Ok(id);
        }
        bail!("Could not determine the Alexa shopping list id (set ALEXA_LIST_ID)")
    }

    /// Single choke point for every HTTP call: throttled, retried on 429/503,
    /// with cookies and the mobile Alexa headers attached.
    async fn request(&self, method: Method, url: &str, body: Option<Value>) -> Result<Value> {
        self.throttler
            .run(async {
                let mut last_status = 0u16;
                for attempt in 0..=self.throttler.max_retries() {
                    if attempt > 0 {
                        tokio::time::sleep(self.throttler.backoff(attempt)).await;
                    }

                    let mut builder = self
                        .http
                        .request(method.clone(), url)
                        .header("Accept", "*/*")
                        .header("Accept-Language", "*")
                        .header("DNT", "1")
                        .header("Upgrade-Insecure-Requests", "1");
                    let current_cookies = self.cookies.lock().await.clone();
                    if let Some(cookie) =
                        cookie_header(&current_cookies, &self.config.amazon_host())
                    {
                        builder = builder.header("Cookie", cookie);
                    }
                    if let Some(payload) = &body {
                        builder = builder
                            .header("Content-Type", "application/json")
                            .json(payload);
                    }

                    let response = match builder.send().await {
                        Ok(resp) => resp,
                        Err(err) => {
                            self.metrics.record_amazon_request("error");
                            return Err(err).with_context(|| format!("Request to {url} failed"));
                        }
                    };
                    let status = response.status();

                    if status == reqwest::StatusCode::UNAUTHORIZED
                        || status == reqwest::StatusCode::FORBIDDEN
                    {
                        self.session_invalid.store(true, Ordering::Relaxed);
                        self.metrics.set_session_ready(false);
                        self.metrics.record_amazon_request("unauthorized");
                        bail!(
                            "Amazon rejected the request (HTTP {}). The session cookies are \
                             missing or expired: log into Amazon in the browser and refresh them \
                             with the alexa_get_cookies tool, or set ALEXA_COOKIES_JSON.",
                            status.as_u16()
                        );
                    }

                    if RETRYABLE_STATUSES.contains(&status.as_u16()) {
                        last_status = status.as_u16();
                        self.metrics.record_amazon_request("retry");
                        warn!("Amazon returned HTTP {last_status}; retrying");
                        continue;
                    }

                    let text = response.text().await.unwrap_or_default();
                    if !status.is_success() {
                        self.metrics.record_amazon_request("error");
                        bail!(
                            "Amazon returned HTTP {status}: {}",
                            text.chars().take(300).collect::<String>()
                        );
                    }
                    self.metrics.record_amazon_request("success");
                    if text.trim().is_empty() {
                        return Ok(Value::Null);
                    }
                    return serde_json::from_str(&text).with_context(|| {
                        format!("Amazon returned invalid JSON ({} bytes)", text.len())
                    });
                }
                self.metrics.record_amazon_request("error");
                bail!(
                    "Amazon kept returning HTTP {last_status} after {} attempts",
                    self.throttler.max_retries() + 1
                )
            })
            .await
    }
}

pub fn build_announce_payload(message: &str, title: &str, locale: &str) -> Result<Value> {
    let start_node = json!({
        "@type": "com.amazon.alexa.behaviors.model.OpaquePayloadOperationNode",
        "type": "AlexaAnnouncement",
        "operationPayload": {
            "expireAfter": "PT5S",
            "content": [{
                "locale": locale,
                "display": { "title": title, "body": message },
                "speak": { "type": "text", "value": message }
            }],
            "target": { "customerId": "" }
        }
    });
    let sequence_json = serde_json::to_string(&json!({
        "@type": "com.amazon.alexa.behaviors.model.Sequence",
        "startNode": start_node
    }))?;
    Ok(json!({
        "behaviorId": "PREVIEW",
        "sequenceJson": sequence_json,
        "status": "ENABLED"
    }))
}

/// Parses the getlistitems payload. The API returns an object keyed by the
/// shopping list id, each value carrying a listItems array.
fn parse_list_response(value: &Value) -> Result<(Option<String>, Vec<ShoppingItem>)> {
    if let Some(object) = value.as_object() {
        for (key, entry) in object {
            if let Some(items) = entry.get("listItems").and_then(Value::as_array) {
                return Ok((Some(key.clone()), parse_items(items)?));
            }
        }
    }
    if let Some(items) = value.get("listItems").and_then(Value::as_array) {
        return Ok((None, parse_items(items)?));
    }
    bail!("Unexpected Alexa response: no 'listItems' array found")
}

fn parse_items(items: &[Value]) -> Result<Vec<ShoppingItem>> {
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        match serde_json::from_value::<ShoppingItem>(item.clone()) {
            Ok(item) => parsed.push(item),
            Err(error) => warn!("Skipping unparsable shopping item: {error}"),
        }
    }
    Ok(parsed)
}

/// Finds an item by id, then by case-insensitive exact name.
pub fn find_item<'a>(items: &'a [ShoppingItem], reference: &str) -> Result<&'a ShoppingItem> {
    if let Some(item) = items.iter().find(|item| item.id == reference) {
        return Ok(item);
    }
    let needle = reference.trim().to_lowercase();
    items
        .iter()
        .find(|item| item.value.trim().to_lowercase() == needle)
        .with_context(|| format!("No shopping list item matches '{reference}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "amzn1.account.AHDW4I2TM4SR4QT6UJH73VQZZANA-SHOPPING_ITEM": {
        "listItems": [
          {"id": "a1", "value": "Lait demi-écrémé", "completed": false, "version": 3},
          {"id": "b2", "value": "Pain", "completed": true, "version": 1}
        ]
      }
    }"#;

    #[test]
    fn parses_list_and_counts() {
        let value: Value = serde_json::from_str(SAMPLE).unwrap();
        let (list_id, items) = parse_list_response(&value).unwrap();
        assert_eq!(
            list_id.as_deref(),
            Some("amzn1.account.AHDW4I2TM4SR4QT6UJH73VQZZANA-SHOPPING_ITEM")
        );
        let list = ShoppingList::from_items(list_id, items);
        assert_eq!(list.total_count, 2);
        assert_eq!(list.active_count, 1);
        assert_eq!(list.completed_count, 1);
        assert_eq!(list.filtered(ItemStatus::Active).len(), 1);
        assert_eq!(list.filtered(ItemStatus::Completed)[0].value, "Pain");
    }

    #[test]
    fn preserves_unknown_fields_for_round_trip() {
        let value: Value = serde_json::from_str(SAMPLE).unwrap();
        let (_, items) = parse_list_response(&value).unwrap();
        let serialized = serde_json::to_value(&items[0]).unwrap();
        assert_eq!(serialized.get("version"), Some(&json!(3)));
    }

    #[test]
    fn finds_items_by_id_or_name() {
        let value: Value = serde_json::from_str(SAMPLE).unwrap();
        let (_, items) = parse_list_response(&value).unwrap();
        assert_eq!(find_item(&items, "a1").unwrap().value, "Lait demi-écrémé");
        assert_eq!(find_item(&items, "pain").unwrap().id, "b2");
        assert!(find_item(&items, "introuvable").is_err());
    }

    #[test]
    fn treats_unknown_payload_as_error() {
        let value = json!({ "unexpected": true });
        assert!(parse_list_response(&value).is_err());
    }

    #[test]
    fn parses_status_filters() {
        assert_eq!(ItemStatus::parse("active"), ItemStatus::Active);
        assert_eq!(ItemStatus::parse("completed"), ItemStatus::Completed);
        assert_eq!(ItemStatus::parse("whatever"), ItemStatus::All);
    }

    #[test]
    fn builds_announce_payload_with_custom_title_and_locale() {
        let payload = build_announce_payload("Test message", "Custom Title", "en-US").unwrap();
        let seq: Value = serde_json::from_str(payload["sequenceJson"].as_str().unwrap()).unwrap();
        let content = &seq["startNode"]["operationPayload"]["content"][0];
        assert_eq!(content["locale"], "en-US");
        assert_eq!(content["display"]["title"], "Custom Title");
        assert_eq!(content["display"]["body"], "Test message");
        assert_eq!(content["speak"]["value"], "Test message");
    }
}

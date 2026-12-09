//! HTTP client for the rqbit API.
//!
//! The request/response logic is shared; only the transport differs:
//! - native: `reqwest::blocking`, polled on GPUI's background executor threads
//!   (GPUI has its own executor, so no tokio runtime is started);
//! - browser (wasm32): GPUI's HTTP client, which on the web platform is the
//!   browser's `fetch`.
//!
//! All methods return `'static` futures; spawn them with
//! `cx.background_executor().spawn(..)`.

pub mod types;

#[cfg(not(target_family = "wasm"))]
mod native;
#[cfg(target_family = "wasm")]
mod web;

#[cfg(not(target_family = "wasm"))]
pub use native::Transport;
#[cfg(target_family = "wasm")]
pub use web::Transport;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use futures::FutureExt;
use futures::future::BoxFuture;
use url::Url;

pub use types::*;

pub type ApiFuture<T> = BoxFuture<'static, anyhow::Result<T>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

/// One HTTP request, as handed to a transport.
pub struct Request {
    pub method: Method,
    pub url: Url,
    pub basic_auth: Option<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub content_type: Option<&'static str>,
    /// `Accept` header (binary endpoints like `/haves` need one).
    pub accept: Option<&'static str>,
    /// Overall timeout (native only; the browser's fetch has none, callers
    /// that need one run their own timer, as the web UI does).
    pub timeout: Option<Duration>,
}

/// What a transport hands back: status code and body.
pub struct RawResponse {
    pub status: u16,
    pub body: Vec<u8>,
    /// Socket endpoints of the connection that carried it (native only;
    /// browsers don't expose them).
    pub conn: Option<ConnEndpoints>,
}

/// The client's view of its TCP connection to the server: the address it
/// actually connected to (after DNS / happy eyeballs) and its own end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnEndpoints {
    pub local: Option<SocketAddr>,
    pub remote: SocketAddr,
}

/// Standard base64 with padding (basic auth headers).
pub fn base64_encode(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// A cheap-to-clone handle to one rqbit server.
#[derive(Clone)]
pub struct ApiClient {
    transport: Transport,
    base: Url,
    basic_auth: Option<(String, String)>,
    last_conn: Arc<Mutex<Option<ConnEndpoints>>>,
}

/// Normalises what the user typed into the connection field into a base URL.
/// Accepts `host:port`, `http://host:port`, `https://host/prefix/` and
/// `http://user:pass@host:port` (basic auth, see RQBIT_HTTP_BASIC_AUTH_USERPASS).
pub fn parse_base_url(input: &str) -> anyhow::Result<Url> {
    let input = input.trim();
    if input.is_empty() {
        bail!("server URL is empty");
    }
    let with_scheme = if input.contains("://") {
        input.to_owned()
    } else {
        format!("http://{input}")
    };
    let mut url = Url::parse(&with_scheme).with_context(|| format!("invalid URL {input:?}"))?;
    match url.scheme() {
        "http" | "https" => {}
        s => bail!("unsupported URL scheme {s:?} (use http:// or https://)"),
    }
    if url.host_str().is_none() {
        bail!("URL {input:?} has no host");
    }
    // Make relative joins keep any path prefix (reverse proxies).
    if !url.path().ends_with('/') {
        let p = format!("{}/", url.path());
        url.set_path(&p);
    }
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

impl ApiClient {
    pub fn new(transport: Transport, mut base: Url) -> Self {
        let basic_auth = if !base.username().is_empty() {
            let user = base.username().to_owned();
            let pass = base.password().unwrap_or_default().to_owned();
            let _ = base.set_username("");
            let _ = base.set_password(None);
            Some((user, pass))
        } else {
            None
        };
        Self {
            transport,
            base,
            basic_auth,
            last_conn: Arc::new(Mutex::new(None)),
        }
    }

    /// Endpoints of the connection used by the latest response (native).
    pub fn last_connection(&self) -> Option<ConnEndpoints> {
        *self.last_conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn note_conn(slot: &Mutex<Option<ConnEndpoints>>, conn: Option<ConnEndpoints>) {
        if conn.is_some() {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = conn;
        }
    }

    /// Base URL without credentials, for display.
    pub fn base_url(&self) -> &Url {
        &self.base
    }

    fn url(&self, path: &str) -> anyhow::Result<Url> {
        self.base
            .join(path.trim_start_matches('/'))
            .with_context(|| format!("bad API path {path}"))
    }

    fn request(&self, method: Method, path: &str) -> ApiFuture<Vec<u8>> {
        match self.url(path) {
            Ok(url) => self.send(method, url, None, None),
            Err(e) => futures::future::ready(Err(e)).boxed(),
        }
    }

    fn send(
        &self,
        method: Method,
        url: Url,
        body: Option<(Vec<u8>, &'static str)>,
        timeout: Option<Duration>,
    ) -> ApiFuture<Vec<u8>> {
        let (body, content_type) = match body {
            Some((b, ct)) => (Some(b), Some(ct)),
            None => (None, None),
        };
        let slot = self.last_conn.clone();
        let fut = self.transport.send(Request {
            method,
            url,
            basic_auth: self.basic_auth.clone(),
            body,
            content_type,
            accept: None,
            timeout,
        });
        async move {
            let resp = fut.await?;
            Self::note_conn(&slot, resp.conn);
            check_status(resp.status, &resp.body)?;
            Ok(resp.body)
        }
        .boxed()
    }

    fn post_json<T: serde::de::DeserializeOwned + Send + 'static>(
        &self,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> ApiFuture<T> {
        let url = match self.url(path) {
            Ok(u) => u,
            Err(e) => return futures::future::ready(Err(e)).boxed(),
        };
        let body = body.map(|b| (b.to_string().into_bytes(), "application/json"));
        let fut = self.send(Method::Post, url, body, None);
        let path = path.to_owned();
        async move { parse_json(&path, &fut.await?) }.boxed()
    }

    /// POST a JSON body, ignoring the response body.
    fn post_json_unit(&self, path: &str, body: &serde_json::Value) -> ApiFuture<()> {
        let url = match self.url(path) {
            Ok(u) => u,
            Err(e) => return futures::future::ready(Err(e)).boxed(),
        };
        let body = (body.to_string().into_bytes(), "application/json");
        self.send(Method::Post, url, Some(body), None)
            .map(|r| r.map(|_| ()))
            .boxed()
    }

    fn get_json<T: serde::de::DeserializeOwned + Send + 'static>(
        &self,
        path: &str,
    ) -> ApiFuture<T> {
        let fut = self.request(Method::Get, path);
        let path = path.to_owned();
        async move { parse_json(&path, &fut.await?) }.boxed()
    }

    fn post(&self, path: &str) -> ApiFuture<()> {
        self.request(Method::Post, path)
            .map(|r| r.map(|_| ()))
            .boxed()
    }

    /// Credentials from the server URL, if any.
    pub fn basic_auth(&self) -> Option<(String, String)> {
        self.basic_auth.clone()
    }

    /// `ws(s)://.../stream/torrents?enc=deflate` (see `crate::feed`).
    pub fn stream_url(&self) -> anyhow::Result<Url> {
        let mut u = self.url("stream/torrents")?;
        let scheme = if u.scheme() == "https" { "wss" } else { "ws" };
        u.set_scheme(scheme)
            .map_err(|_| anyhow::anyhow!("can't make a WebSocket URL from {u}"))?;
        u.set_query(Some(&format!("enc=deflate&tick_ms={}", crate::feed::transport::TICK.as_millis())));
        Ok(u)
    }

    /// Delta polling fallback: `GET /stream/torrents?since=<seq>&epoch=<epoch>`
    /// (a snapshot without `since`).
    pub fn poll_torrent_list(&self, since: Option<(u64, String)>) -> ApiFuture<serde_json::Value> {
        let path = match since {
            Some((seq, epoch)) => format!(
                "stream/torrents?since={seq}&epoch={}",
                url::form_urlencoded::byte_serialize(epoch.as_bytes()).collect::<String>()
            ),
            None => "stream/torrents".to_owned(),
        };
        self.get_json(&path)
    }

    /// `GET /torrents?with_stats=true` — the same bulk call the web UI polls.
    pub fn list_torrents(&self) -> ApiFuture<ListTorrentsResponse> {
        self.get_json("torrents?with_stats=true")
    }

    pub fn start(&self, id: usize) -> ApiFuture<()> {
        self.post(&format!("torrents/{id}/start"))
    }

    pub fn pause(&self, id: usize) -> ApiFuture<()> {
        self.post(&format!("torrents/{id}/pause"))
    }

    pub fn restart(&self, id: usize) -> ApiFuture<()> {
        self.post(&format!("torrents/{id}/restart"))
    }

    /// Soft re-check of a torrent in error state (web UI "Fix errors").
    pub fn fix_errors(&self, id: usize) -> ApiFuture<()> {
        self.post(&format!("torrents/{id}/fix_errors"))
    }

    /// Full re-hash of all pieces (`POST /torrents/{id}/recheck`).
    pub fn recheck(&self, id: usize) -> ApiFuture<()> {
        self.post(&format!("torrents/{id}/recheck"))
    }

    /// Repair damaged files (punch out unreadable ranges, re-download).
    /// `files` = None repairs all damaged files.
    pub fn repair_files(&self, id: usize, files: Option<Vec<usize>>) -> ApiFuture<()> {
        let body = match files {
            Some(f) => serde_json::json!({ "files": f }),
            None => serde_json::json!({}),
        };
        self.post_json_unit(&format!("torrents/{id}/repair_files"), &body)
    }

    /// Queue order: action is "top" | "up" | "down" | "bottom".
    pub fn queue_move(&self, ids: &[usize], action: &str) -> ApiFuture<()> {
        self.post_json_unit(
            "torrents/queue/move",
            &serde_json::json!({ "ids": ids, "action": action }),
        )
    }

    /// `GET /torrents/{id}`: name, files (with `included`), output folder.
    pub fn get_details(&self, id: usize) -> ApiFuture<TorrentDetails> {
        self.get_json(&format!("torrents/{id}"))
    }

    /// `GET /torrents/{id}/haves`: piece bitfield, MSB first.
    pub fn get_haves(&self, id: usize) -> ApiFuture<Vec<u8>> {
        let url = match self.url(&format!("torrents/{id}/haves")) {
            Ok(u) => u,
            Err(e) => return futures::future::ready(Err(e)).boxed(),
        };
        let slot = self.last_conn.clone();
        let fut = self.transport.send(Request {
            method: Method::Get,
            url,
            basic_auth: self.basic_auth.clone(),
            body: None,
            content_type: None,
            accept: Some("application/octet-stream"),
            timeout: None,
        });
        async move {
            let resp = fut.await?;
            Self::note_conn(&slot, resp.conn);
            check_status(resp.status, &resp.body)?;
            Ok(resp.body)
        }
        .boxed()
    }

    pub fn get_peer_stats(&self, id: usize) -> ApiFuture<PeerStatsSnapshot> {
        self.get_json(&format!("torrents/{id}/peer_stats?state=live"))
    }

    pub fn update_only_files(&self, id: usize, files: &[usize]) -> ApiFuture<()> {
        self.post_json_unit(
            &format!("torrents/{id}/update_only_files"),
            &serde_json::json!({ "only_files": files }),
        )
    }

    /// `POST /torrents/{id}/category`: a missing key is unchanged, null clears it.
    pub fn set_category(&self, id: usize, update: &serde_json::Value) -> ApiFuture<()> {
        self.post_json_unit(&format!("torrents/{id}/category"), update)
    }

    pub fn rename_file(&self, id: usize, file_id: usize, new_path: &str) -> ApiFuture<()> {
        self.post_json_unit(
            &format!("torrents/{id}/rename_file"),
            &serde_json::json!({ "file_id": file_id, "new_path": new_path }),
        )
    }

    /// Move (or copy) the torrent's files. `into`: `destination` is the folder to put the
    /// torrent in (a multi-file torrent goes to `<destination>/<TorrentName>`); otherwise
    /// it is the torrent's folder itself.
    pub fn relocate(&self, id: usize, destination: &str, copy: bool, into: bool) -> ApiFuture<()> {
        self.post_json_unit(
            &format!("torrents/{id}/relocate"),
            &serde_json::json!({ "destination": destination, "copy": copy, "into": into }),
        )
    }

    pub fn get_events(&self, q: &EventQuery) -> ApiFuture<EventPage> {
        let mut qs = url::form_urlencoded::Serializer::new(String::new());
        if let Some(v) = &q.kind {
            qs.append_pair("kind", v);
        }
        if let Some(v) = q.torrent_id {
            qs.append_pair("torrent_id", &v.to_string());
        }
        if let Some(v) = &q.info_hash {
            qs.append_pair("info_hash", v);
        }
        if let Some(v) = &q.severity {
            qs.append_pair("severity", v);
        }
        if let Some(v) = q.before_seq {
            qs.append_pair("before_seq", &v.to_string());
        }
        if let Some(v) = q.since_seq {
            qs.append_pair("since_seq", &v.to_string());
        }
        if let Some(v) = q.limit {
            qs.append_pair("limit", &v.to_string());
        }
        let qs = qs.finish();
        self.get_json(&if qs.is_empty() {
            "events".to_owned()
        } else {
            format!("events?{qs}")
        })
    }

    pub fn get_events_summary(&self, since_seq: Option<u64>) -> ApiFuture<EventSummary> {
        self.get_json(&match since_seq {
            Some(s) => format!("events/summary?since_seq={s}"),
            None => "events/summary".to_owned(),
        })
    }

    pub fn reset_event_counters(&self) -> ApiFuture<()> {
        self.post("events/counters/reset")
    }

    /// `GET /cleanup/roots`: scan roots, defaults and the latest scan.
    pub fn cleanup_roots(&self) -> ApiFuture<CleanupRootsResponse> {
        self.get_json("cleanup/roots")
    }

    /// `GET /cleanup/scan`: dry run (read-only; changes nothing).
    pub fn cleanup_scan(&self, roots: &[String], min_age_minutes: Option<u64>) -> ApiFuture<CleanupScan> {
        self.get_json(&cleanup_scan_path(roots, min_age_minutes))
    }

    /// `GET /cleanup/scan_result`: a recent scan (default: the latest).
    pub fn cleanup_scan_result(&self, scan_id: Option<&str>) -> ApiFuture<CleanupScan> {
        self.get_json(&match scan_id {
            Some(id) => format!(
                "cleanup/scan_result?scan_id={}",
                encode_path_segment(id)
            ),
            None => "cleanup/scan_result".to_owned(),
        })
    }

    /// `POST /cleanup/apply`: quarantine (default) or delete (needs `confirm`).
    pub fn cleanup_apply(
        &self,
        scan_id: &str,
        item_ids: &[u32],
        delete: bool,
    ) -> ApiFuture<CleanupApplyOutcome> {
        let body = serde_json::json!({
            "scan_id": scan_id,
            "item_ids": item_ids,
            "action": if delete { "delete" } else { "quarantine" },
            "confirm": delete,
        });
        self.post_json("cleanup/apply", Some(&body))
    }

    /// `GET /cleanup/quarantine`.
    pub fn cleanup_quarantine(&self) -> ApiFuture<QuarantineList> {
        self.get_json("cleanup/quarantine")
    }

    /// `POST /cleanup/restore`: put a whole quarantine batch back.
    pub fn cleanup_restore(&self, batch: &str) -> ApiFuture<()> {
        self.post_json_unit("cleanup/restore", &serde_json::json!({ "batch": batch }))
    }

    /// `POST /cleanup/purge`: permanently delete a quarantine batch.
    pub fn cleanup_purge(&self, batch: &str) -> ApiFuture<()> {
        self.post_json_unit(
            "cleanup/purge",
            &serde_json::json!({ "batch": batch, "confirm": true }),
        )
    }

    /// `GET /public_ip`: the server's public addresses (its own egress).
    pub fn public_ip(&self, refresh: bool) -> ApiFuture<PublicIp> {
        self.get_json(if refresh {
            "public_ip?refresh=true"
        } else {
            "public_ip"
        })
    }

    /// `GET /stats`: session totals and speeds (header stats).
    pub fn session_stats(&self) -> ApiFuture<SessionStats> {
        self.get_json("stats")
    }

    pub fn fs_roots(&self) -> ApiFuture<FsRootsResponse> {
        self.get_json("fs/roots")
    }

    pub fn fs_list(&self, path: &str) -> ApiFuture<FsListResponse> {
        let qs: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("path", path)
            .finish();
        self.get_json(&format!("fs/list?{qs}"))
    }

    /// Add a .torrent file that already exists on the server.
    pub fn add_from_server_path(
        &self,
        path: &str,
        overwrite: bool,
    ) -> ApiFuture<AddTorrentResponse> {
        let qs: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("overwrite", if overwrite { "true" } else { "false" })
            .append_pair("from_server_path", path)
            .finish();
        self.post_json(&format!("torrents?{qs}"), None)
    }

    /// `POST /admin/reload`: re-read preferences.json etc. from disk.
    pub fn admin_reload(&self) -> ApiFuture<()> {
        self.post("admin/reload")
    }

    /// `POST /admin/restart`: restart the rqbit process (if supported).
    pub fn admin_restart(&self) -> ApiFuture<()> {
        self.post("admin/restart")
    }

    /// `POST /torrents/{id}/remove` with an explicit policy (None = saved default).
    pub fn remove(&self, id: usize, policy: Option<RemovePolicy>) -> ApiFuture<RemoveOutcome> {
        let body = serde_json::json!({
            "policy": policy.map(|p| p.to_json()).unwrap_or_else(|| "default".into())
        });
        self.post_json(&format!("torrents/{id}/remove"), Some(&body))
    }

    /// `GET /torrents/remove_preview?ids=…`: complete/incomplete counts for the dialog.
    pub fn remove_preview(&self, ids: &[usize]) -> ApiFuture<RemovePreview> {
        let ids: Vec<String> = ids.iter().map(|i| i.to_string()).collect();
        self.get_json(&format!("torrents/remove_preview?ids={}", ids.join(",")))
    }

    pub fn get_rules(&self, id: usize) -> ApiFuture<TorrentRulesView> {
        self.get_json(&format!("torrents/{id}/rules"))
    }

    /// `override`: `null` = back to the global rules.
    pub fn set_rules(&self, id: usize, override_: serde_json::Value) -> ApiFuture<TorrentRulesView> {
        self.post_json(
            &format!("torrents/{id}/rules"),
            Some(&serde_json::json!({ "override": override_ })),
        )
    }

    pub fn get_download_order(&self, id: usize) -> ApiFuture<DownloadOrderView> {
        self.get_json(&format!("torrents/{id}/download_order"))
    }

    /// Patch: absent = unchanged, null = inherit (see the server docs).
    pub fn set_download_order(
        &self,
        id: usize,
        patch: &serde_json::Value,
    ) -> ApiFuture<DownloadOrderView> {
        self.post_json(&format!("torrents/{id}/download_order"), Some(patch))
    }

    /// Removes the torrent and deletes its downloaded files.
    pub fn delete(&self, id: usize) -> ApiFuture<()> {
        self.post(&format!("torrents/{id}/delete"))
    }

    /// Removes the torrent from the session but keeps the downloaded files
    /// (`/forget`, as opposed to `/delete`).
    pub fn forget(&self, id: usize) -> ApiFuture<()> {
        self.post(&format!("torrents/{id}/forget"))
    }

    /// `POST /torrents`: add a magnet / http(s) URL or .torrent file bytes,
    /// with the same query parameters as the web UI (overwrite, output_folder,
    /// magnet_timeout_secs, add_job_id, is_url).
    pub fn add_torrent(
        &self,
        source: AddSource,
        opts: &AddTorrentOpts,
    ) -> ApiFuture<AddTorrentResponse> {
        let mut url = match self.url("torrents") {
            Ok(u) => u,
            Err(e) => return futures::future::ready(Err(e)).boxed(),
        };
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("overwrite", if opts.overwrite { "true" } else { "false" });
            if let Some(f) = opts.output_folder.as_deref().filter(|f| !f.is_empty()) {
                q.append_pair("output_folder", f);
            }
            if let Some(t) = opts.magnet_timeout_secs {
                q.append_pair("magnet_timeout_secs", &t.to_string());
            }
            if opts.defer_metadata {
                q.append_pair("defer_metadata", "true");
            }
            if let Some(id) = &opts.add_job_id {
                q.append_pair("add_job_id", id);
            }
            if let Some(p) = opts.paused {
                q.append_pair("paused", if p { "true" } else { "false" });
            }
            if let Some(id) = &opts.add_dialog_id {
                q.append_pair("add_dialog_id", id);
            }
            match &source {
                AddSource::Url(_) => {
                    q.append_pair("is_url", "true");
                }
                AddSource::ServerPath(p) => {
                    q.append_pair("from_server_path", p);
                }
                AddSource::TorrentFile(_) => {}
            }
        }
        let body = match source {
            AddSource::Url(u) => Some((u.into_bytes(), "text/plain")),
            AddSource::TorrentFile(b) => Some((b, "application/x-bittorrent")),
            AddSource::ServerPath(_) => None,
        };
        let fut = self.send(Method::Post, url, body, opts.timeout);
        async move { parse_json("torrents", &fut.await?) }.boxed()
    }

    /// `GET /add_jobs/{id}`: what the server is doing with an in-flight add.
    pub fn get_add_job(&self, job_id: &str) -> ApiFuture<AddJobStatus> {
        self.get_json(&format!("add_jobs/{}", encode_path_segment(job_id)))
    }

    /// `POST /add_jobs/{id}/cancel`.
    pub fn cancel_add_job(&self, job_id: &str) -> ApiFuture<AddJobCancelOutcome> {
        self.post_json(
            &format!("add_jobs/{}/cancel", encode_path_segment(job_id)),
            None,
        )
    }

    /// `POST /add_dialog/{id}/heartbeat`: the Add window is still open.
    pub fn add_dialog_heartbeat(&self, dialog_id: &str) -> ApiFuture<()> {
        self.post(&format!(
            "add_dialog/{}/heartbeat",
            encode_path_segment(dialog_id)
        ))
    }

    /// `POST /add_dialog/{id}/finish`: the Add window closed; start what it held.
    pub fn add_dialog_finish(&self, dialog_id: &str) -> ApiFuture<()> {
        self.post(&format!("add_dialog/{}/finish", encode_path_segment(dialog_id)))
    }

    /// `GET /torrents/limits`.
    pub fn get_limits(&self) -> ApiFuture<LimitsConfig> {
        self.get_json("torrents/limits")
    }

    /// `POST /torrents/limits`.
    pub fn set_limits(&self, limits: &LimitsConfig) -> ApiFuture<()> {
        let v = serde_json::to_value(limits).unwrap_or_default();
        self.post_json_unit("torrents/limits", &v)
    }

    /// `GET /torrents/preferences`, kept as raw JSON so saving round-trips
    /// fields this client doesn't know about.
    pub fn get_preferences(&self) -> ApiFuture<serde_json::Map<String, serde_json::Value>> {
        self.get_json("torrents/preferences")
    }

    /// `POST /torrents/preferences` (the full object, like the web UI).
    pub fn set_preferences(
        &self,
        prefs: &serde_json::Map<String, serde_json::Value>,
    ) -> ApiFuture<()> {
        let v = serde_json::Value::Object(prefs.clone());
        self.post_json_unit("torrents/preferences", &v)
    }

    /// `GET /admin`.
    pub fn get_admin_status(&self) -> ApiFuture<AdminStatus> {
        self.get_json("admin")
    }

    /// `POST /admin/config` with a patch (only the changed keys).
    pub fn update_admin_config(&self, patch: &serde_json::Value) -> ApiFuture<()> {
        self.post_json_unit("admin/config", patch)
    }
}

/// What to add.
#[derive(Clone)]
pub enum AddSource {
    /// Magnet link or http(s) URL of a .torrent.
    Url(String),
    /// Contents of a .torrent file.
    TorrentFile(Vec<u8>),
    /// A .torrent file on the server (`from_server_path`, "Browse server").
    ServerPath(String),
}

#[derive(Clone, Debug, Default)]
pub struct AddTorrentOpts {
    pub overwrite: bool,
    pub output_folder: Option<String>,
    pub magnet_timeout_secs: Option<u64>,
    /// Magnets: return at once; the server resolves metadata in the background.
    /// Current servers always do this; kept for older servers.
    pub defer_metadata: bool,
    pub add_job_id: Option<String>,
    pub timeout: Option<Duration>,
    /// `Some(true)` add paused, `Some(false)` start; `None` = the server's
    /// "When a torrent is added" preference.
    pub paused: Option<bool>,
    /// The Add window's id ("Start after I finish the Add dialog").
    pub add_dialog_id: Option<String>,
}

/// `cleanup/scan?roots=a,b&min_age_minutes=N` (roots comma-joined, like the web UI).
fn cleanup_scan_path(roots: &[String], min_age_minutes: Option<u64>) -> String {
    let mut qs = url::form_urlencoded::Serializer::new(String::new());
    if !roots.is_empty() {
        qs.append_pair("roots", &roots.join(","));
    }
    if let Some(m) = min_age_minutes {
        qs.append_pair("min_age_minutes", &m.to_string());
    }
    let qs = qs.finish();
    if qs.is_empty() {
        "cleanup/scan".to_owned()
    } else {
        format!("cleanup/scan?{qs}")
    }
}

fn encode_path_segment(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn parse_json<T: serde::de::DeserializeOwned>(path: &str, body: &[u8]) -> anyhow::Result<T> {
    serde_json::from_slice(body).with_context(|| {
        format!(
            "unexpected response from {path} (is this an rqbit server?): {}",
            String::from_utf8_lossy(&body[..body.len().min(200)])
        )
    })
}

fn check_status(status: u16, body: &[u8]) -> anyhow::Result<()> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    let text = String::from_utf8_lossy(body);
    let msg = serde_json::from_slice::<ApiErrorBody>(body)
        .ok()
        .and_then(|e| e.human_readable)
        .unwrap_or_else(|| text.trim().to_owned());
    if status == 401 {
        bail!(
            "HTTP 401 Unauthorized: use http://user:pass@host:port if the server has basic auth enabled"
        );
    }
    if msg.is_empty() {
        bail!("HTTP {status}");
    }
    bail!("HTTP {status}: {msg}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_normalisation() {
        assert_eq!(
            parse_base_url("localhost:3030").unwrap().as_str(),
            "http://localhost:3030/"
        );
        assert_eq!(
            parse_base_url(" https://example.com/rqbit ")
                .unwrap()
                .as_str(),
            "https://example.com/rqbit/"
        );
        assert!(parse_base_url("").is_err());
        assert!(parse_base_url("ftp://x").is_err());
    }

    #[test]
    fn credentials_are_split_out() {
        let c = ApiClient::new(
            Transport::new().unwrap(),
            parse_base_url("http://u:p@h:1").unwrap(),
        );
        assert_eq!(c.base_url().as_str(), "http://h:1/");
        assert_eq!(c.basic_auth, Some(("u".into(), "p".into())));
        assert_eq!(
            c.url("torrents/5/start").unwrap().as_str(),
            "http://h:1/torrents/5/start"
        );
    }

    #[test]
    fn status_errors() {
        assert!(check_status(200, b"").is_ok());
        let e = check_status(400, br#"{"human_readable":"nope"}"#).unwrap_err();
        assert_eq!(e.to_string(), "HTTP 400: nope");
        assert!(
            check_status(401, b"")
                .unwrap_err()
                .to_string()
                .contains("user:pass")
        );
    }

    #[test]
    fn cleanup_scan_query() {
        assert_eq!(cleanup_scan_path(&[], None), "cleanup/scan");
        assert_eq!(
            cleanup_scan_path(&["/a b".into(), "/c".into()], Some(0)),
            "cleanup/scan?roots=%2Fa+b%2C%2Fc&min_age_minutes=0"
        );
    }

    #[test]
    fn cleanup_types_parse() {
        let s: CleanupScan = serde_json::from_str(
            r#"{"scan_id":"x","time":1,"roots":["/d"],"min_age_minutes":60,
               "items":[{"id":3,"path":"/d/a","root":"/d","kind":"dir","size":5,"mtime":null,"files":2,"reason":"r"}],
               "skipped":{"recent":1,"symlinks":0,"hidden":2,"errors":[],"truncated":false},
               "total_bytes":5,"torrents_checked":4,"protected_folders":0,"scheduled":false,"duration_ms":3}"#,
        )
        .unwrap();
        assert_eq!(s.items[0].id, 3);
        assert_eq!(s.items[0].mtime, None);
        assert_eq!(s.skipped.hidden, 2);
        let r: CleanupRootsResponse = serde_json::from_str(
            r#"{"roots":[{"path":"/d","kind":"download","default_on":true,"exists":true}],"min_age_minutes":60,"scan_hours":null,"allowed_parents":[],"latest_scan":null}"#,
        )
        .unwrap();
        assert!(r.roots[0].default_on);
        assert!(r.latest_scan.is_none());
    }
}

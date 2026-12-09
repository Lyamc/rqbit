use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    io::Read,
    net::SocketAddr,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use crate::{
    ApiError, CreateTorrentOptions, FileInfos, ManagedTorrent, ManagedTorrentShared,
    api::TorrentIdOrHash,
    api_error::WithStatus,
    bitv_factory::{BitVFactory, NonPersistentBitVFactory},
    create_torrent,
    create_torrent_file::CreateTorrentResult,
    dht_utils::{ReadMetainfoResult, read_metainfo_from_peer_receiver},
    filename_sanitize::{sanitize_file_renames, sanitize_relative_path},
    ip_ranges::IpRanges,
    limits::{Limits, LimitsConfig, load_persisted_limits, save_persisted_limits},
    listen::{Accept, ListenerOptions},
    merge_streams::merge_streams,
    peer_connection::PeerConnectionOptions,
    read_buf::ReadBuf,
    session_persistence::{SessionPersistenceStore, json::JsonSessionPersistenceStore},
    session_admin::AdminConfigStore,
    session_preferences::{SessionPreferences, SessionPreferencesStore, CompletionAction, apply_incomplete_suffix_to_renames, run_shell_hook_async, run_shell_hook_checked},
    session_stats::SessionStats,
    spawn_utils::BlockingSpawner,
    storage::{
        BoxStorageFactory, StorageFactoryExt, TorrentStorage, filesystem::FilesystemStorageFactory,
    },
    stream_connect::{
        ConnectionKind, ConnectionOptions, SocksProxyConfig, StreamConnector, StreamConnectorArgs,
    },
    torrent_state::{
        ManagedTorrentHandle, ManagedTorrentLocked, ManagedTorrentOptions, ManagedTorrentState,
        TorrentMetadata, TorrentStateLive, initializing::TorrentStateInitializing,
    },
    type_aliases::{BoxAsyncReadVectored, BoxAsyncWrite, PeerStream},
};
use anyhow::{Context, bail};
use arc_swap::ArcSwapOption;
use bencode::bencode_serialize_to_writer;
use buffers::{ByteBuf, ByteBufOwned};
use bytes::Bytes;
use clone_to_owned::CloneToOwned;
use dht::{Dht, DhtBuilder, DhtConfig, DhtPersistenceConfig, Id20, PersistentDht, dht_listen_addr};
use futures::{
    FutureExt, Stream, StreamExt, TryFutureExt,
    future::BoxFuture,
    stream::{BoxStream, FuturesUnordered},
};
use http::StatusCode;
use itertools::Itertools;
use librqbit_core::{
    crate_version,
    directories::get_configuration_directory,
    magnet::Magnet,
    peer_id::generate_azereus_style,
    spawn_utils::spawn_with_cancel,
    torrent_metainfo::{TorrentMetaV1Owned, ValidatedTorrentMetaV1Info},
};
use librqbit_lsd::{LocalServiceDiscovery, LocalServiceDiscoveryOptions};
use librqbit_utp::BindDevice;
use parking_lot::RwLock;
use peer_binary_protocol::Handshake;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::{Instrument, debug, debug_span, error, info, trace, warn};

use crate::add_job::{AddJob, AddJobStage, AddJobs, CancelOnDrop};
use tracker_comms::{TrackerComms, UdpTrackerClient};

pub const SUPPORTED_SCHEMES: [&str; 3] = ["http:", "https:", "magnet:"];

pub type TorrentId = usize;

struct ParsedTorrentFile {
    meta: TorrentMetaV1Owned,
    torrent_bytes: Bytes,
}

fn torrent_from_bytes(bytes: Bytes) -> anyhow::Result<ParsedTorrentFile> {
    trace!(
        "all fields in torrent: {:#?}",
        bencode::dyn_from_bytes::<ByteBuf>(&bytes)
    );
    let parsed = librqbit_core::torrent_metainfo::torrent_from_bytes(&bytes)?;
    Ok(ParsedTorrentFile {
        meta: parsed.clone_to_owned(Some(&bytes)),
        torrent_bytes: bytes,
    })
}

#[derive(Default)]
pub struct SessionDatabase {
    pub(crate) torrents: HashMap<TorrentId, ManagedTorrentHandle>,
}

impl SessionDatabase {
    fn add_torrent(&mut self, torrent: ManagedTorrentHandle, id: TorrentId) {
        self.torrents.insert(id, torrent);
    }
}

pub struct Session {
    // Core state and services
    pub(crate) db: RwLock<SessionDatabase>,
    next_id: AtomicUsize,
    pub(crate) bitv_factory: Arc<dyn BitVFactory>,
    spawner: BlockingSpawner,

    // Network
    peer_id: Id20,
    announce_port: Option<u16>,
    listen_addr: Option<SocketAddr>,
    dht: Option<Dht>,
    pub(crate) connector: Arc<StreamConnector>,
    reqwest_client: reqwest::Client,
    udp_tracker_client: UdpTrackerClient,
    disable_trackers: bool,

    // Lifecycle management
    cancellation_token: CancellationToken,
    _cancellation_token_drop_guard: DropGuard,

    // Runtime settings
    output_folder: PathBuf,
    peer_opts: PeerConnectionOptions,
    default_storage_factory: Option<BoxStorageFactory>,
    pub(crate) persistence: Option<Arc<dyn SessionPersistenceStore>>,
    trackers: HashSet<url::Url>,

    lsd: Option<LocalServiceDiscovery>,

    // Limits and throttling
    pub(crate) concurrent_initialize_semaphore: Arc<tokio::sync::Semaphore>,
    pub ratelimits: Limits,

    /// In-flight add requests that clients can poll / cancel.
    pub add_jobs: AddJobs,
    /// Torrents held paused by open Add dialogs ("Start after I finish the Add dialog").
    pub add_dialogs: crate::add_dialog::AddDialogs,

    /// Session-level preferences (persisted as preferences.json).
    pub preferences: SessionPreferencesStore,
    /// Queueing (active torrent limits) and persisted queue order.
    pub(crate) queue: Arc<crate::torrent_queue::TorrentQueue>,
    /// Rolling event log (repairs, recovery failures, I/O errors) + repair counters.
    pub(crate) events: Arc<crate::event_log::EventLog>,
    /// Automatic rules: persisted per-torrent counters and overrides.
    pub(crate) rules: Arc<crate::torrent_rules::RulesStore>,
    /// Orphan cleanup: recent scans + quarantine index.
    pub(crate) cleanup: Arc<crate::orphan_cleanup::CleanupState>,
    /// Torrents with a policy removal in progress.
    finishing: parking_lot::Mutex<HashSet<TorrentId>>,

    /// Admin/server settings (persisted as admin.json). Restart often required.
    pub admin: AdminConfigStore,

    /// Magnets accepted with `defer_metadata`, resolving in the background.
    pub(crate) pending: crate::pending_magnets::PendingMagnets,

    /// Path for persisted rate limits (limits.json).
    limits_path: PathBuf,

    pub blocklist: IpRanges,
    pub allowlist: Option<IpRanges>,

    // Monitoring / tracing / logging
    pub(crate) stats: Arc<SessionStats>,
    root_span: Option<tracing::Span>,

    // Feature flags
    #[cfg(feature = "disable-upload")]
    _disable_upload: bool,
    pub ipv4_only: bool,
    /// 0 = no session default (unlimited / engine default). Live-updatable via preferences.
    peer_limit: AtomicUsize,
    client_name_and_version: String,
}

/// A 40 character hex string is a v1 info hash. Checking the length alone
/// also matches URLs that happen to be 40 characters long, such as
/// https://nyaa.si/download/1234567.torrent.
fn is_bare_info_hash(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

async fn torrent_from_url(
    reqwest_client: &reqwest::Client,
    url: &str,
) -> anyhow::Result<ParsedTorrentFile> {
    let response = reqwest_client
        .get(url)
        .send()
        .await
        .context("error downloading torrent metadata")?;
    if !response.status().is_success() {
        bail!("GET {} returned {}", url, response.status())
    }
    let b = response
        .bytes()
        .await
        .with_context(|| format!("error reading response body from {url}"))?;
    torrent_from_bytes(b).context("error decoding torrent")
}

fn compute_only_files_regex<ByteBuf: AsRef<[u8]>>(
    torrent: &ValidatedTorrentMetaV1Info<ByteBuf>,
    filename_re: &str,
) -> anyhow::Result<Vec<usize>> {
    let filename_re = regex::Regex::new(filename_re).context("filename regex is incorrect")?;
    let mut only_files = Vec::new();
    for (idx, fd) in torrent.iter_file_details().enumerate() {
        let full_path = fd.filename.to_pathbuf();
        if filename_re.is_match(full_path.to_str().unwrap()) {
            only_files.push(idx);
        }
    }
    if only_files.is_empty() {
        bail!("none of the filenames match the given regex")
    }
    Ok(only_files)
}

fn compute_only_files(
    info: &ValidatedTorrentMetaV1Info<ByteBufOwned>,
    only_files: Option<Vec<usize>>,
    only_files_regex: Option<String>,
    list_only: bool,
) -> anyhow::Result<Option<Vec<usize>>> {
    match (only_files, only_files_regex) {
        (Some(_), Some(_)) => {
            bail!("only_files and only_files_regex are mutually exclusive");
        }
        (Some(only_files), None) => {
            let total_files = info.iter_file_lengths().count();
            for id in only_files.iter().copied() {
                if id >= total_files {
                    bail!("file id {} is out of range", id);
                }
            }
            Ok(Some(only_files))
        }
        (None, Some(filename_re)) => {
            let only_files = compute_only_files_regex(info, &filename_re)?;
            for (idx, fd) in info.iter_file_details().enumerate() {
                if !only_files.contains(&idx) {
                    continue;
                }
                if !list_only {
                    info!(filename=?fd.filename, "will download");
                }
            }
            Ok(Some(only_files))
        }
        (None, None) => Ok(None),
    }
}

fn merge_two_optional_streams<T>(
    s1: Option<impl Stream<Item = T> + Unpin + Send + 'static>,
    s2: Option<impl Stream<Item = T> + Unpin + Send + 'static>,
) -> Option<BoxStream<'static, T>> {
    match (s1, s2) {
        (Some(s1), None) => Some(Box::pin(s1)),
        (None, Some(s2)) => Some(Box::pin(s2)),
        (Some(s1), Some(s2)) => Some(Box::pin(merge_streams(s1, s2))),
        (None, None) => None,
    }
}

/// Options for adding new torrents to the session.
//
// Serialize/deserialize is for Tauri.
#[derive(Default, Serialize, Deserialize)]
pub struct AddTorrentOptions {
    /// Start in paused state.
    #[serde(default)]
    pub paused: bool,
    /// A regex to only download files matching it.
    pub only_files_regex: Option<String>,
    /// An explicit list of file IDs to download.
    /// To see the file indices, run with "list_only".
    pub only_files: Option<Vec<usize>>,
    /// Allow writing on top of existing files, including when resuming a torrent.
    /// You probably want to set it, however for safety it's not default.
    ///
    /// Even when all the torrent pieces have been written, `overwrite` needs to
    /// be enabled in order to resume/seed the torrent.
    #[serde(default)]
    pub overwrite: bool,
    /// Only list the files in the torrent without starting it.
    #[serde(default)]
    pub list_only: bool,
    /// The output folder for the torrent. If not set, the session's default one will be used.
    pub output_folder: Option<String>,
    /// Sub-folder within session's default output folder. Will error if "output_folder" if also set.
    /// By default, multi-torrent files are downloaded to a sub-folder.
    pub sub_folder: Option<String>,
    /// Peer connection options, timeouts etc. If not set, session's defaults will be used.
    pub peer_opts: Option<PeerConnectionOptions>,

    /// Force a refresh interval for polling trackers.
    pub force_tracker_interval: Option<Duration>,

    #[serde(default)]
    pub disable_trackers: bool,

    #[serde(default)]
    pub ratelimits: LimitsConfig,

    /// Initial peers to start of with.
    pub initial_peers: Option<Vec<SocketAddr>>,

    /// Max concurrent connected peers.
    pub peer_limit: Option<usize>,

    /// This is used to restore the session from serialized state.
    pub preferred_id: Option<usize>,

    #[serde(skip)]
    pub storage_factory: Option<BoxStorageFactory>,

    // Custom trackers
    pub trackers: Option<Vec<String>>,

    /// Restored per-file relative path renames (file_id -> relative path).
    #[serde(default)]
    pub file_renames: Option<std::collections::HashMap<usize, PathBuf>>,

    /// Restored from the session store: `file_renames` already describe the files on
    /// disk (the incomplete extension is not added again).
    #[serde(skip)]
    pub restored: bool,

    /// Restored: torrent folder that files were being moved into one by one.
    #[serde(skip)]
    pub move_dest: Option<PathBuf>,

    /// Optional Newznab/Torznab category id from indexer (survives session restore).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torznab_category: Option<u32>,
    /// Category display name, e.g. "Anime - English-translated".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Where the category comes from, e.g. "nyaa".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category_source: Option<String>,
    /// The source's own category id, e.g. "1_2".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category_id: Option<String>,

    /// Adopt data left by another client in `output_folder` ("transfer from
    /// other client"): `"auto"` (`"qbit"` is accepted as an alias). Before the
    /// initial check, a file missing under its final name but present as a
    /// unique `<name><suffix>` sibling (`.!qB`, `.part`, ...) that passes a
    /// piece-hash sample is renamed to the name rqbit expects (never deleted
    /// or truncated). Existing files larger than the torrent expects make the
    /// add fail instead of being truncated. See [`crate::adopt`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adopt_foreign_incomplete: Option<String>,

    /// Client-chosen id to poll (`GET /add_jobs/{id}`) or cancel
    /// (`POST /add_jobs/{id}/cancel`) this add while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_job_id: Option<String>,

    /// Stop waiting for magnet metadata after this long (default: wait forever). The
    /// add then returns a [`crate::pending_magnets::MetadataNotReady`] error, which the
    /// HTTP API / placeholder resolver turn into "keep resolving in the background";
    /// it is never reported as a failed add.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub magnet_resolve_timeout: Option<Duration>,

    /// HTTP API: accepted for compatibility, no effect. Magnets are always queued at
    /// once with a reserved id and resolved in the background (see
    /// [`crate::pending_magnets`]) unless `wait_for_metadata` is set.
    #[serde(default)]
    pub defer_metadata: bool,

    /// HTTP API, magnets only: wait for the metadata before answering (the old
    /// blocking behaviour). If it doesn't arrive within `magnet_resolve_timeout` / the
    /// request timeout, the magnet is queued as a resolving placeholder and that is
    /// returned: never an error.
    #[serde(default)]
    pub wait_for_metadata: bool,
}

/// Context marking an add error as caused by malformed input (a URL that can't be
/// fetched or isn't a .torrent, unparseable .torrent bytes, an unsupported scheme).
/// The HTTP API answers these with 400 `invalid_input`.
#[derive(Debug, Clone, Copy)]
pub struct InvalidAddInput(pub &'static str);

impl std::fmt::Display for InvalidAddInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl AddTorrentOptions {
    /// The category from `category`, `category_source`, `category_id` and
    /// `torznab_category`, validated and normalized.
    pub fn torrent_category(&self) -> anyhow::Result<crate::source_category::TorrentCategory> {
        crate::source_category::TorrentCategory::from_parts(
            self.category.as_deref(),
            self.category_source.as_deref(),
            self.category_id.as_deref(),
            self.torznab_category,
        )
    }

    /// Validate the category parts and store them normalized (trimmed, empty as none,
    /// lowercase source).
    pub fn normalize_category(&mut self) -> anyhow::Result<()> {
        let c = self.torrent_category()?;
        self.category = c.name;
        self.category_source = c.source;
        self.category_id = c.id;
        Ok(())
    }
}

pub struct ListOnlyResponse {
    pub info_hash: Id20,
    pub info: ValidatedTorrentMetaV1Info<ByteBufOwned>,
    pub only_files: Option<Vec<usize>>,
    pub output_folder: PathBuf,
    pub seen_peers: Vec<SocketAddr>,
    pub torrent_bytes: Bytes,
}

#[allow(clippy::large_enum_variant)]
pub enum AddTorrentResponse {
    AlreadyManaged(TorrentId, ManagedTorrentHandle),
    ListOnly(ListOnlyResponse),
    Added(TorrentId, ManagedTorrentHandle),
}

impl AddTorrentResponse {
    pub fn into_handle(self) -> Option<ManagedTorrentHandle> {
        match self {
            Self::AlreadyManaged(_, handle) => Some(handle),
            Self::ListOnly(_) => None,
            Self::Added(_, handle) => Some(handle),
        }
    }
}

pub fn read_local_file_including_stdin(filename: &str) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::new();
    if filename == "-" {
        std::io::stdin()
            .read_to_end(&mut buf)
            .context("error reading stdin")?;
    } else {
        std::fs::File::open(filename)
            .context("error opening")?
            .read_to_end(&mut buf)
            .context("error reading")?;
    }
    Ok(buf)
}

pub enum AddTorrent<'a> {
    Url(Cow<'a, str>),
    TorrentFileBytes(Bytes),
}

impl<'a> AddTorrent<'a> {
    // Don't call this from HTTP API.
    #[inline(never)]
    pub fn from_cli_argument(path: &'a str) -> anyhow::Result<Self> {
        if SUPPORTED_SCHEMES.iter().any(|s| path.starts_with(s)) {
            return Ok(Self::Url(Cow::Borrowed(path)));
        }
        if path.len() == 40 && !Path::new(path).exists() && Magnet::parse(path).is_ok() {
            return Ok(Self::Url(Cow::Borrowed(path)));
        }
        Self::from_local_filename(path)
    }

    pub fn from_url(url: impl Into<Cow<'a, str>>) -> Self {
        Self::Url(url.into())
    }

    pub fn from_bytes(bytes: impl Into<Bytes>) -> Self {
        Self::TorrentFileBytes(bytes.into())
    }

    // Don't call this from HTTP API.
    #[inline(never)]
    pub fn from_local_filename(filename: &str) -> anyhow::Result<Self> {
        let file = read_local_file_including_stdin(filename)
            .with_context(|| format!("error reading local file {filename:?}"))?;
        Ok(Self::TorrentFileBytes(file.into()))
    }

    pub fn into_bytes(self) -> Bytes {
        match self {
            Self::Url(s) => s.into_owned().into_bytes().into(),
            Self::TorrentFileBytes(b) => b,
        }
    }
}

pub enum SessionPersistenceConfig {
    /// The filename for persistence. By default uses an OS-specific folder.
    Json { folder: Option<PathBuf> },
    #[cfg(feature = "postgres")]
    Postgres { connection_string: String },
}

impl SessionPersistenceConfig {
    pub fn default_json_persistence_folder() -> anyhow::Result<PathBuf> {
        let dir = get_configuration_directory("session")?;
        Ok(dir.data_dir().to_owned())
    }
}

/// Configuration for the DHT subsystem.
/// Set to `None` in `SessionOptions::dht` to disable DHT entirely.
pub struct DhtSessionConfig {
    /// Bootstrap nodes (host:port or ip:port). Uses built-in defaults if None.
    pub bootstrap_addrs: Option<Vec<String>>,
    /// The DHT listen port. Priority: this explicit port -> persisted port
    /// (when persistence is enabled) -> random. The bind IP is derived from
    /// `SessionOptions::ipv4_only` (`0.0.0.0` if true, `[::]` otherwise).
    /// Use `SessionOptions::bind_device_name` to scope the bind to a specific
    /// network interface.
    pub port: Option<u16>,
    /// Persistence behavior. If None, persistence is disabled.
    pub persistence: Option<DhtPersistenceConfig>,
}

impl Default for DhtSessionConfig {
    fn default() -> Self {
        Self {
            bootstrap_addrs: None,
            port: None,
            persistence: Some(DhtPersistenceConfig::default()),
        }
    }
}

pub struct SessionOptions {
    /// DHT configuration. Set to None to disable DHT entirely.
    /// Defaults to DHT enabled with persistence.
    pub dht: Option<DhtSessionConfig>,

    /// What network device to bind to for DHT, BT-UDP, BT-TCP, trackers and LSD.
    /// On OSX will use IP(V6)_BOUND_IF, on Linux will use SO_BINDTODEVICE.
    pub bind_device_name: Option<String>,

    /// Disable tracker communication
    pub disable_trackers: bool,

    /// Enable fastresume, to restore state quickly after restart.
    pub fastresume: bool,

    /// Turn on to dump session contents into a file periodically, so that on next start
    /// all remembered torrents will continue where they left off.
    pub persistence: Option<SessionPersistenceConfig>,

    /// The peer ID to use. If not specified, a random one will be generated.
    pub peer_id: Option<Id20>,

    /// Options for listening on TCP and/or uTP for incoming connections.
    pub listen: Option<ListenerOptions>,
    /// Options for connecting to peers (for outgiong connections).
    pub connect: Option<ConnectionOptions>,

    pub default_storage_factory: Option<BoxStorageFactory>,

    pub cancellation_token: Option<CancellationToken>,

    /// how many concurrent torrent initializations can happen
    pub concurrent_init_limit: Option<usize>,

    /// How many blocking threads does the tokio runtime have.
    /// Will limit blocking work to that number to avoid starving the runtime.
    pub runtime_worker_threads: Option<usize>,

    /// the root span to use. If not set will be None.
    pub root_span: Option<tracing::Span>,

    pub ratelimits: LimitsConfig,

    pub blocklist_url: Option<String>,
    pub allowlist_url: Option<String>,

    // The list of tracker URLs to always use for each torrent.
    pub trackers: HashSet<url::Url>,

    /// Default peer limit per torrent.
    pub peer_limit: Option<usize>,

    #[cfg(feature = "disable-upload")]
    pub disable_upload: bool,

    /// Disable LSD multicast
    pub disable_local_service_discovery: bool,

    /// Force IPv4 only.
    pub ipv4_only: bool,

    /// Override the client name and version used in User-Agent headers and
    /// peer extended handshakes. Defaults to "rqbit X.Y.Z".
    pub client_name_and_version: Option<String>,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            dht: Some(DhtSessionConfig::default()),
            bind_device_name: None,
            disable_trackers: false,
            fastresume: false,
            persistence: None,
            peer_id: None,
            listen: None,
            connect: None,
            default_storage_factory: None,
            cancellation_token: None,
            concurrent_init_limit: None,
            runtime_worker_threads: None,
            root_span: None,
            ratelimits: LimitsConfig::default(),
            blocklist_url: None,
            allowlist_url: None,
            trackers: HashSet::new(),
            peer_limit: None,
            #[cfg(feature = "disable-upload")]
            disable_upload: false,
            disable_local_service_discovery: false,
            ipv4_only: false,
            client_name_and_version: None,
        }
    }
}

fn torrent_file_from_info_bytes(info_bytes: &[u8], trackers: &[url::Url]) -> anyhow::Result<Bytes> {
    #[derive(Serialize)]
    struct Tmp<'a> {
        announce: &'a str,
        #[serde(rename = "announce-list")]
        announce_list: &'a [&'a [url::Url]],
        info: bencode::raw_value::RawValue<&'a [u8]>,
    }

    let mut w = Vec::new();
    let v = Tmp {
        info: bencode::raw_value::RawValue(info_bytes),
        announce: trackers.first().map(|s| s.as_str()).unwrap_or(""),
        announce_list: &[trackers],
    };
    bencode_serialize_to_writer(&v, &mut w)?;
    Ok(w.into())
}

pub(crate) struct CheckedIncomingConnection {
    pub kind: ConnectionKind,
    pub addr: SocketAddr,
    pub reader: BoxAsyncReadVectored,
    pub writer: BoxAsyncWrite,
    pub read_buf: ReadBuf,
    pub handshake: Handshake,
}

struct InternalAddResult {
    info_hash: Id20,
    metadata: Option<TorrentMetadata>,
    trackers: Vec<url::Url>,
    name: Option<String>,
}

impl Session {
    /// Create a new session with default options.
    /// The passed in folder will be used as a default unless overridden per torrent.
    /// It will run a DHT server/client, a TCP listener and .
    #[inline(never)]
    pub fn new(default_output_folder: PathBuf) -> BoxFuture<'static, anyhow::Result<Arc<Self>>> {
        Self::new_with_opts(default_output_folder, SessionOptions::default())
    }

    pub fn cancellation_token(&self) -> &CancellationToken {
        &self.cancellation_token
    }

    /// Session default download / output folder.
    pub fn get_default_output_folder(&self) -> &Path {
        &self.output_folder
    }

    pub fn client_name_and_version(&self) -> &str {
        &self.client_name_and_version
    }

    /// Create a new session with options.
    #[inline(never)]
    pub fn new_with_opts(
        default_output_folder: PathBuf,
        mut opts: SessionOptions,
    ) -> BoxFuture<'static, anyhow::Result<Arc<Self>>> {
        async move {
            let peer_id = opts
                .peer_id
                .unwrap_or_else(|| generate_azereus_style(*b"rQ", crate_version!()));
            let token = opts.cancellation_token.take().unwrap_or_default();

            #[cfg(feature = "disable-upload")]
            if opts.disable_upload {
                warn!("uploading disabled");
            }

            let bind_device = match opts.bind_device_name.as_ref() {
                Some(name) => Some(
                    BindDevice::new_from_name(name)
                        .with_context(|| format!("error creating bind device {name}"))?,
                ),
                None => None,
            };

            let listen_result = if let Some(listen_opts) = opts.listen.take() {
                Some(
                    listen_opts
                        .start(
                            opts.root_span.as_ref().and_then(|s| s.id()),
                            token.child_token(),
                            bind_device.as_ref(),
                        )
                        .await
                        .context("error starting listeners")?,
                )
            } else {
                None
            };

            let dht = if let Some(dht_config) = opts.dht.take() {
                let dht = if let Some(persistence_config) = dht_config.persistence {
                    PersistentDht::create(
                        persistence_config,
                        dht_config.port,
                        opts.ipv4_only,
                        dht_config.bootstrap_addrs,
                        Some(token.clone()),
                        bind_device.as_ref(),
                    )
                    .await
                    .context("error initializing persistent DHT")?
                } else {
                    let listen_addr = dht_listen_addr(dht_config.port, None, opts.ipv4_only);
                    DhtBuilder::with_config(DhtConfig {
                        bootstrap_addrs: dht_config.bootstrap_addrs,
                        cancellation_token: Some(token.child_token()),
                        bind_device: bind_device.as_ref(),
                        listen_addr: Some(listen_addr),
                        ..Default::default()
                    })
                    .await
                    .context("error initializing DHT")?
                };

                Some(dht)
            } else {
                None
            };
            let peer_opts = opts
                .connect
                .as_ref()
                .and_then(|p| p.peer_opts)
                .unwrap_or_default();

            async fn persistence_factory(
                opts: &SessionOptions,
                spawner: BlockingSpawner,
            ) -> anyhow::Result<(
                Option<Arc<dyn SessionPersistenceStore>>,
                Arc<dyn BitVFactory>,
            )> {
                macro_rules! make_result {
                    ($store:expr) => {
                        if opts.fastresume {
                            Ok((Some($store.clone()), $store))
                        } else {
                            Ok((Some($store), Arc::new(NonPersistentBitVFactory {})))
                        }
                    };
                }

                match &opts.persistence {
                    Some(SessionPersistenceConfig::Json { folder }) => {
                        let folder = match folder.as_ref() {
                            Some(f) => f.clone(),
                            None => SessionPersistenceConfig::default_json_persistence_folder()?,
                        };

                        let s = Arc::new(
                            JsonSessionPersistenceStore::new(folder, spawner)
                                .await
                                .context("error initializing JsonSessionPersistenceStore")?,
                        );

                        make_result!(s)
                    }
                    #[cfg(feature = "postgres")]
                    Some(SessionPersistenceConfig::Postgres { connection_string }) => {
                        use crate::session_persistence::postgres::PostgresSessionStorage;
                        let p = Arc::new(PostgresSessionStorage::new(connection_string).await?);
                        make_result!(p)
                    }
                    None => Ok((None, Arc::new(NonPersistentBitVFactory {}))),
                }
            }

            const DEFAULT_BLOCKING_THREADS_IF_NOT_SET: usize = 8;
            let spawner = BlockingSpawner::new(
                opts.runtime_worker_threads
                    .unwrap_or(DEFAULT_BLOCKING_THREADS_IF_NOT_SET),
            );

            let (persistence, bitv_factory) = persistence_factory(&opts, spawner.clone())
                .await
                .context("error initializing session persistence store")?;

            let proxy_url = opts.connect.as_ref().and_then(|s| s.proxy_url.as_ref());
            let proxy_config = match proxy_url {
                Some(pu) => Some(
                    SocksProxyConfig::parse(pu)
                        .with_context(|| format!("error parsing proxy url {pu}"))?,
                ),
                None => None,
            };

            let client_name_and_version = opts
                .client_name_and_version
                .unwrap_or_else(|| crate::client_name_and_version().to_owned());

            let reqwest_client = {
                let builder = if let Some(proxy_url) = proxy_url {
                    let proxy = reqwest::Proxy::all(proxy_url)
                        .context("error creating socks5 proxy for HTTP")?;
                    reqwest::Client::builder().proxy(proxy)
                } else {
                    #[allow(unused_mut)]
                    let mut b = reqwest::Client::builder();
                    #[cfg(not(windows))]
                    if let Some(bd) = opts.bind_device_name.as_ref() {
                        b = b.interface(bd);
                    }
                    b
                };

                builder
                    .user_agent(&client_name_and_version)
                    .build()
                    .context("error building HTTP(S) client")?
            };

            let stream_connector = Arc::new(
                StreamConnector::new(StreamConnectorArgs {
                    enable_tcp: opts.connect.as_ref().map(|c| c.enable_tcp).unwrap_or(true),
                    socks_proxy_config: proxy_config,
                    utp_socket: listen_result.as_ref().and_then(|l| l.utp_socket.clone()),
                    bind_device: bind_device.clone(),
                    ipv4_only: opts.ipv4_only,
                })
                .await
                .context("error creating stream connector")?,
            );

            let blocklist = if let Some(blocklist_url) = opts.blocklist_url {
                info!(url = blocklist_url, "loading p2p blocklist");
                let bl = IpRanges::load_from_url(&reqwest_client, &blocklist_url)
                    .await
                    .with_context(|| format!("error reading blocklist from {blocklist_url}"))?;
                info!(len = bl.len(), "loaded blocklist");
                bl
            } else {
                IpRanges::default()
            };

            let allowlist = if let Some(allowlist_url) = opts.allowlist_url {
                info!(url = allowlist_url, "loading p2p allowlist");
                let al = IpRanges::load_from_url(&reqwest_client, &allowlist_url)
                    .await
                    .with_context(|| format!("error reading allowlist from {allowlist_url}"))?;
                info!(len = al.len(), "loaded allowlist");
                Some(al)
            } else {
                None
            };

            let udp_tracker_client = UdpTrackerClient::new(token.clone(), bind_device.as_ref())
                .await
                .context("error creating UDP tracker client")?;

            let lsd = {
                if opts.disable_local_service_discovery {
                    None
                } else {
                    LocalServiceDiscovery::new(LocalServiceDiscoveryOptions {
                        cancel_token: token.clone(),
                        bind_device: bind_device.as_ref(),
                        ..Default::default()
                    })
                    .await
                    .inspect_err(|e| warn!("error starting local service discovery: {e:#}"))
                    .ok()
                }
            };

            let preferences_path = {
                let folder = match &opts.persistence {
                    Some(SessionPersistenceConfig::Json { folder: Some(f) }) => f.clone(),
                    Some(SessionPersistenceConfig::Json { folder: None }) => {
                        SessionPersistenceConfig::default_json_persistence_folder()
                            .unwrap_or_else(|_| default_output_folder.clone())
                    }
                    #[cfg(feature = "postgres")]
                    Some(SessionPersistenceConfig::Postgres { .. }) => {
                        SessionPersistenceConfig::default_json_persistence_folder()
                            .unwrap_or_else(|_| default_output_folder.clone())
                    }
                    None => SessionPersistenceConfig::default_json_persistence_folder()
                        .unwrap_or_else(|_| default_output_folder.clone()),
                };
                folder.join("preferences.json")
            };
            let preferences = SessionPreferencesStore::load_or_default(preferences_path.clone()).await;
            let initial_peer_limit = preferences
                .get()
                .peer_limit
                .or(opts.peer_limit)
                .unwrap_or(0);
            let admin_path = preferences_path
                .parent()
                .map(|p| p.join("admin.json"))
                .unwrap_or_else(|| PathBuf::from("admin.json"));
            let admin = AdminConfigStore::load_or_default(admin_path).await;
            let pending = crate::pending_magnets::PendingMagnets::load(
                preferences_path
                    .parent()
                    .map(|p| p.join("pending-magnets.json"))
                    .unwrap_or_else(|| PathBuf::from("pending-magnets.json")),
            );
            let add_dialogs = crate::add_dialog::AddDialogs::load(
                preferences_path
                    .parent()
                    .map(|p| p.join("add-dialog-holds.json"))
                    .unwrap_or_else(|| PathBuf::from("add-dialog-holds.json")),
            );
            let queue = Arc::new(crate::torrent_queue::TorrentQueue::load(
                preferences_path
                    .parent()
                    .map(|p| p.join("queue.json"))
                    .unwrap_or_else(|| PathBuf::from("queue.json")),
            ));
            let events = {
                let dir = preferences_path
                    .parent()
                    .map(|p| p.to_owned())
                    .unwrap_or_else(|| PathBuf::from("."));
                let cap = preferences.event_log_max_bytes();
                Arc::new(
                    tokio::task::spawn_blocking(move || {
                        crate::event_log::EventLog::open(&dir, cap)
                    })
                    .await
                    .context("event log open task panicked")?,
                )
            };
            let rules = Arc::new(crate::torrent_rules::RulesStore::load(
                preferences_path
                    .parent()
                    .map(|p| p.join("torrent-rules.json"))
                    .unwrap_or_else(|| PathBuf::from("torrent-rules.json")),
            ));
            let cleanup = Arc::new(crate::orphan_cleanup::CleanupState::new(
                preferences_path
                    .parent()
                    .map(|p| p.join("cleanup-quarantine.json"))
                    .unwrap_or_else(|| PathBuf::from("cleanup-quarantine.json")),
            ));
            let limits_path = preferences_path
                .parent()
                .map(|p| p.join("limits.json"))
                .unwrap_or_else(|| PathBuf::from("limits.json"));
            let mut ratelimits_config = opts.ratelimits;
            if let Some(persisted) = load_persisted_limits(&limits_path).await {
                // UI-persisted limits override CLI/env defaults across restarts.
                ratelimits_config = persisted;
            }

            let session = Arc::new(Self {
                persistence,
                bitv_factory,
                peer_id,
                dht,
                peer_opts,
                spawner: spawner.clone(),
                output_folder: default_output_folder,
                next_id: AtomicUsize::new(0),
                db: RwLock::new(Default::default()),
                _cancellation_token_drop_guard: token.clone().drop_guard(),
                cancellation_token: token,
                announce_port: listen_result.as_ref().and_then(|l| l.announce_port),
                listen_addr: listen_result.as_ref().map(|l| l.addr),
                default_storage_factory: opts.default_storage_factory,
                reqwest_client,
                connector: stream_connector,
                root_span: opts.root_span,
                stats: Arc::new(SessionStats::new()),
                concurrent_initialize_semaphore: Arc::new(tokio::sync::Semaphore::new(
                    opts.concurrent_init_limit.unwrap_or(3),
                )),
                udp_tracker_client,
                ratelimits: Limits::new(ratelimits_config),
                add_jobs: AddJobs::default(),
                add_dialogs,
                preferences,
                queue,
                events,
                rules,
                cleanup,
                finishing: Default::default(),
                admin,
                pending,
                limits_path,
                ipv4_only: opts.ipv4_only,
                trackers: opts.trackers,
                disable_trackers: opts.disable_trackers,
                peer_limit: AtomicUsize::new(initial_peer_limit),
                client_name_and_version,

                #[cfg(feature = "disable-upload")]
                _disable_upload: opts.disable_upload,
                blocklist,
                allowlist,
                lsd,
            });

            // Event log: close I/O-error aggregation windows, persist counters.
            session.spawn(
                debug_span!(parent: session.rs(), "event_log_tick"),
                "event_log_tick",
                {
                    let events = session.events.clone();
                    async move {
                        loop {
                            tokio::time::sleep(Duration::from_secs(15)).await;
                            let ev = events.clone();
                            let _ = crate::event_log::off_runtime(move || ev.tick()).await;
                        }
                        #[allow(unreachable_code)]
                        Ok::<_, anyhow::Error>(())
                    }
                },
            );

            if let Some(mut listen) = listen_result {
                if let Some(tcp) = listen.tcp_socket.take() {
                    let max_pending_incoming_handshake_checks =
                        listen.max_pending_incoming_handshake_checks;
                    session.spawn(
                        debug_span!(parent: session.rs(), "tcp_listen", addr = ?listen.addr),
                        "tcp_listen",
                        {
                            let this = session.clone();
                            async move {
                                this.task_listener(tcp, max_pending_incoming_handshake_checks)
                                    .await
                            }
                        },
                    );
                }
                if let Some(utp) = listen.utp_socket.take() {
                    let max_pending_incoming_handshake_checks =
                        listen.max_pending_incoming_handshake_checks;
                    session.spawn(
                        debug_span!(parent: session.rs(), "utp_listen", addr = ?listen.addr),
                        "utp_listen",
                        {
                            let this = session.clone();
                            async move {
                                this.task_listener(utp, max_pending_incoming_handshake_checks)
                                    .await
                            }
                        },
                    );
                }
                if listen.enable_upnp_port_forwarding
                    && let Some(announce_port) = listen.announce_port
                {
                    info!(port = announce_port, "starting UPnP port forwarder");
                    let bind_device = bind_device.clone();
                    session.spawn(
                        debug_span!(parent: session.rs(), "upnp_forward", port = announce_port),
                        "upnp_forward",
                        Self::task_upnp_port_forwarder(announce_port, bind_device),
                    );
                }
            }

            if let Some(persistence) = session.persistence.as_ref() {
                info!("will use {persistence:?} for session persistence");

                let mut ps = persistence.stream_all().await?;
                let mut added_all = false;
                let mut futs = FuturesUnordered::new();

                while !added_all || !futs.is_empty() {
                    // NOTE: this closure exists purely to workaround rustfmt screwing up when inlining it.
                    let add_torrent_span = |info_hash: &Id20| -> tracing::Span {
                        debug_span!(parent: session.rs(), "add_torrent", info_hash=?info_hash)
                    };
                    tokio::select! {
                        Some(res) = futs.next(), if !futs.is_empty() => {
                            if let Err(e) = res {
                                error!("error adding torrent to session: {e:#}");
                            }
                        }
                        st = ps.next(), if !added_all => {
                            match st {
                                Some(st) => {
                                    let (id, st) = st?;
                                    let span = add_torrent_span(st.info_hash());
                                    let (add_torrent, mut opts) = st.into_add_torrent()?;
                                    opts.preferred_id = Some(id);
                                    let fut = session.add_torrent(add_torrent, Some(opts));
                                    let fut = fut.instrument(span);
                                    futs.push(fut);
                                },
                                None => added_all = true
                            };
                        }
                    };
                }
            }

            session.start_speed_estimator_updater();
            session.start_queue_manager();
            session.resume_pending_magnets();
            session.start_add_dialog_reaper();
            session.start_rules_manager();
            session.start_cleanup_scheduler();

            Ok(session)
        }
        .boxed()
    }

    async fn check_incoming_connection(
        self: Arc<Self>,
        addr: SocketAddr,
        kind: ConnectionKind,
        mut reader: BoxAsyncReadVectored,
        writer: BoxAsyncWrite,
    ) -> anyhow::Result<(Arc<TorrentStateLive>, CheckedIncomingConnection)> {
        let rwtimeout = self
            .peer_opts
            .read_write_timeout
            .unwrap_or_else(|| Duration::from_secs(10));

        let incoming_ip = addr.ip();
        if self.blocklist.has(incoming_ip) {
            self.stats
                .counters
                .blocked_incoming
                .fetch_add(1, Ordering::Relaxed);
            bail!("Incoming ip {incoming_ip} is in blocklist");
        }
        if self.allowlist.as_ref().is_some_and(|l| !l.has(incoming_ip)) {
            self.stats
                .counters
                .blocked_incoming
                .fetch_add(1, Ordering::Relaxed);
            bail!("Incoming ip {incoming_ip} is not in allowlist");
        }

        let mut read_buf = ReadBuf::new();
        let h = read_buf
            .read_handshake(&mut reader, rwtimeout)
            .await
            .context("error reading handshake")?;
        trace!("received handshake from {addr}: {:?}", h);

        if h.peer_id == self.peer_id {
            bail!("seems like we are connecting to ourselves, ignoring");
        }

        let (id, torrent) = self
            .db
            .read()
            .torrents
            .iter()
            .find(|(_, t)| t.info_hash() == h.info_hash)
            .map(|(id, t)| (*id, t.clone()))
            .with_context(|| format!("didn't find a matching torrent {:?}", h.info_hash))?;

        let live = torrent
            .live_wait_initializing(Duration::from_secs(5))
            .await
            .with_context(|| format!("torrent {id} is not live, ignoring connection"))?;

        Ok((
            live,
            CheckedIncomingConnection {
                addr,
                reader,
                writer,
                kind,
                handshake: h,
                read_buf,
            },
        ))
    }

    async fn task_listener<A: Accept>(
        self: Arc<Self>,
        l: A,
        max_pending_incoming_handshake_checks: usize,
    ) -> anyhow::Result<()> {
        let mut futs = FuturesUnordered::new();
        let session = Arc::downgrade(&self);
        drop(self);

        loop {
            tokio::select! {
                r = l.accept(), if futs.len() < max_pending_incoming_handshake_checks => {
                    match r {
                        Ok((addr, (read, write))) => {
                            trace!("accepted connection from {addr}");
                            let session = session.upgrade().context("session is dead")?;
                            let span = debug_span!(parent: session.rs(), "incoming", addr=%addr);
                            futs.push(
                                session.check_incoming_connection(addr, A::KIND, Box::new(read), Box::new(write))
                                    .map_err(|e| {
                                        debug!("error checking incoming connection: {e:#}");
                                        e
                                    })
                                    .instrument(span)
                            );
                        }
                        Err(e) => {
                            warn!("error accepting: {e:#}");
                            // Whatever is the reason, ensure we are not stuck trying to
                            // accept indefinitely.
                            tokio::time::sleep(Duration::from_secs(10)).await;
                            continue
                        }
                    }
                },
                Some(Ok((live, checked))) = futs.next(), if !futs.is_empty() => {
                    let (addr, kind) = (checked.addr, checked.kind);
                    if let Err(e) = live.add_incoming_peer(checked) {
                        warn!(?addr, ?kind, "error handing over incoming connection: {e:#}");
                    }
                },
                else => continue,
            }
        }
    }

    async fn task_upnp_port_forwarder(
        port: u16,
        bind_device: Option<BindDevice>,
    ) -> anyhow::Result<()> {
        let pf = librqbit_upnp::UpnpPortForwarder::new(vec![port], None, bind_device)?;
        pf.run_forever().await
    }

    pub fn get_dht(&self) -> Option<&Dht> {
        self.dht.as_ref()
    }

    fn merge_peer_opts(&self, other: Option<PeerConnectionOptions>) -> PeerConnectionOptions {
        let other = match other {
            Some(o) => o,
            None => self.peer_opts,
        };
        PeerConnectionOptions {
            connect_timeout: other.connect_timeout.or(self.peer_opts.connect_timeout),
            read_write_timeout: other
                .read_write_timeout
                .or(self.peer_opts.read_write_timeout),
            keep_alive_interval: other
                .keep_alive_interval
                .or(self.peer_opts.keep_alive_interval),
            max_request_window: other
                .max_request_window
                .or(self.peer_opts.max_request_window),
        }
    }

    /// Spawn a task in the context of the session.
    #[track_caller]
    pub fn spawn(
        &self,
        span: tracing::Span,
        name: impl Into<Cow<'static, str>>,
        fut: impl std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
    ) {
        spawn_with_cancel(span, name, self.cancellation_token.clone(), fut);
    }

    pub(crate) fn rs(&self) -> Option<tracing::Id> {
        self.root_span.as_ref().and_then(|s| s.id())
    }

    /// Stop the session and all managed tasks.
    pub async fn stop(&self) {
        let torrents = self
            .db
            .read()
            .torrents
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for torrent in torrents {
            if let Err(e) = torrent.pause() {
                debug!("error pausing torrent: {e:#}");
            }
        }
        self.cancellation_token.cancel();
        // this sucks, but hopefully will be enough
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    /// Run a callback given the currently managed torrents.
    pub fn with_torrents<R>(
        &self,
        callback: impl Fn(&mut dyn Iterator<Item = (TorrentId, &ManagedTorrentHandle)>) -> R,
    ) -> R {
        callback(&mut self.db.read().torrents.iter().map(|(id, t)| (*id, t)))
    }

    /// Add a torrent to the session.
    #[inline(never)]
    pub fn add_torrent<'a>(
        self: &'a Arc<Self>,
        add: AddTorrent<'a>,
        opts: Option<AddTorrentOptions>,
    ) -> BoxFuture<'a, anyhow::Result<AddTorrentResponse>> {
        async move {
            let mut opts = opts.unwrap_or_default();
            let job = match opts.add_job_id.take() {
                Some(id) => self.add_jobs.register(id)?,
                None => AddJob::new(None),
            };
            // If this future is dropped (HTTP client went away, timeout)
            // before the torrent is committed, the add is cancelled.
            let _cancel_on_drop = CancelOnDrop(job.clone());
            let res = self.add_torrent_with_job(add, opts, &job).await;
            job.finish(match &res {
                Ok(AddTorrentResponse::Added(id, _)) => AddJobStage::Added { torrent_id: *id },
                Ok(AddTorrentResponse::AlreadyManaged(id, _)) => {
                    AddJobStage::AlreadyManaged { torrent_id: *id }
                }
                Ok(AddTorrentResponse::ListOnly(_)) => AddJobStage::ListOnly,
                // Not a failure: the caller queues the magnet as a resolving
                // placeholder and finishes the job with its id.
                Err(e) if crate::pending_magnets::is_metadata_wait(e) => {
                    AddJobStage::ResolvingMetadata
                }
                Err(e) => AddJobStage::Failed {
                    error: format!("{e:#}"),
                },
            });
            res
        }
        .instrument(debug_span!(parent: self.rs(), "add_torrent"))
        .boxed()
    }

    async fn add_torrent_with_job(
        self: &Arc<Self>,
        add: AddTorrent<'_>,
        mut opts: AddTorrentOptions,
        job: &Arc<AddJob>,
    ) -> anyhow::Result<AddTorrentResponse> {
        {
            let add_res = match add {
                AddTorrent::Url(magnet)
                    if magnet.starts_with("magnet:") || is_bare_info_hash(&magnet) =>
                {
                    let magnet = Magnet::parse(&magnet)
                        .context("provided path is not a valid magnet URL")?;
                    let info_hash = magnet
                        .as_id20()
                        .context("magnet link didn't contain a BTv1 infohash")?;
                    if let Some(so) = magnet.get_select_only() {
                        // Only overwrite opts.only_files if user didn't specify
                        if opts.only_files.is_none() {
                            opts.only_files = Some(so);
                        }
                    }

                    InternalAddResult {
                        info_hash,
                        trackers: magnet
                            .trackers
                            .into_iter()
                            .filter_map(|t| url::Url::parse(&t).ok())
                            .collect(),
                        metadata: None,
                        name: magnet.name,
                    }
                }
                other => {
                    let torrent = match other {
                        AddTorrent::Url(url)
                            if url.starts_with("http://") || url.starts_with("https://") =>
                        {
                            job.set_stage(AddJobStage::FetchingTorrent);
                            job.cancellable(async {
                                torrent_from_url(&self.reqwest_client, &url)
                                    .await
                                    .context(InvalidAddInput("the .torrent URL didn't give a usable .torrent"))
                            })
                            .await?
                        }
                        AddTorrent::Url(url) => {
                            return Err(anyhow::anyhow!(
                                "unsupported URL {:?}. Supporting magnet:, http:, and https",
                                url
                            )
                            .context(InvalidAddInput("unsupported URL")));
                        }
                        AddTorrent::TorrentFileBytes(bytes) => torrent_from_bytes(bytes)
                            .context("error decoding torrent")
                            .context(InvalidAddInput("not a valid .torrent file"))?,
                    };

                    let mut trackers = torrent
                        .meta
                        .iter_announce()
                        .unique()
                        .filter_map(|tracker| match std::str::from_utf8(tracker.as_ref()) {
                            Ok(url) => Some(url.to_owned()),
                            Err(_) => {
                                warn!("cannot parse tracker url as utf-8, ignoring");
                                None
                            }
                        })
                        .collect::<Vec<_>>();
                    if let Some(custom_trackers) = opts.trackers.clone() {
                        trackers.extend(custom_trackers);
                    }

                    let metadata = (|| {
                        TorrentMetadata::new(
                            torrent.meta.info.data.validate()?,
                            torrent.torrent_bytes,
                            torrent.meta.info.raw_bytes.0,
                        )
                    })()
                    .context(InvalidAddInput("not a valid .torrent file"))?;
                    InternalAddResult {
                        info_hash: torrent.meta.info_hash,
                        metadata: Some(metadata),
                        trackers: trackers
                            .iter()
                            .filter_map(|t| url::Url::parse(t).ok())
                            .collect(),
                        name: None,
                    }
                }
            };

            self.add_torrent_internal(add_res, opts, job).await
        }
    }

    fn get_default_subfolder_for_torrent(
        &self,
        info: &ValidatedTorrentMetaV1Info<ByteBufOwned>,
        magnet_name: Option<&str>,
    ) -> anyhow::Result<Option<PathBuf>> {
        let files = info
            .iter_file_details()
            .map(|fd| Ok((fd.filename.to_pathbuf(), fd.len)))
            .collect::<anyhow::Result<Vec<(PathBuf, u64)>>>()?;
        if files.len() < 2 {
            return Ok(None);
        }

        fn check_valid(pb: &Path) -> anyhow::Result<()> {
            if pb.components().any(|x| !matches!(x, Component::Normal(_))) {
                bail!("path traversal in torrent name detected")
            }
            Ok(())
        }

        if let Some(name) = info.name()
            && !name.is_empty()
        {
            let pb = PathBuf::from(name.as_ref());
            check_valid(&pb)?;
            return Ok(Some(pb));
        };
        if let Some(name) = magnet_name {
            let pb = PathBuf::from(name);
            check_valid(&pb)?;
            return Ok(Some(pb));
        }
        // Let the subfolder name be the longest filename
        let longest = files
            .iter()
            .max_by_key(|(_, l)| l)
            .unwrap()
            .0
            .file_stem()
            .context("can't determine longest filename")?;
        Ok::<_, anyhow::Error>(Some(PathBuf::from(longest)))
    }

    async fn add_torrent_internal(
        self: &Arc<Self>,
        add_res: InternalAddResult,
        mut opts: AddTorrentOptions,
        job: &Arc<AddJob>,
    ) -> anyhow::Result<AddTorrentResponse> {
        let InternalAddResult {
            info_hash,
            metadata,
            trackers,
            name,
        } = add_res;

        let private = metadata.as_ref().is_some_and(|m| m.info.info().private);

        let make_peer_rx = || {
            self.make_peer_rx(
                info_hash,
                trackers.clone(),
                !opts.paused && !opts.list_only,
                opts.force_tracker_interval,
                opts.initial_peers.clone().unwrap_or_default(),
                private,
            )
        };

        let mut seen_peers = Vec::new();

        let (metadata, peer_rx) = {
            match metadata {
                Some(metadata) => {
                    let mut peer_rx = None;
                    if !opts.paused && !opts.list_only {
                        peer_rx = make_peer_rx();
                    }
                    (metadata, peer_rx)
                }
                None => {
                    use crate::pending_magnets::{MetadataNotReady, is_metadata_wait};
                    job.set_stage(AddJobStage::ResolvingMetadata);
                    // Anything below only means "no metadata yet" (never a failed add):
                    // callers keep the magnet resolving in the background.
                    let peer_rx = make_peer_rx().ok_or_else(|| {
                        MetadataNotReady(
                            "no way to find peers right now (DHT off, no trackers, no initial peers)"
                                .into(),
                        )
                    })?;
                    let resolve = job.cancellable(self.resolve_magnet(
                        info_hash,
                        peer_rx,
                        &trackers,
                        opts.peer_opts,
                    ));
                    let res = match opts.magnet_resolve_timeout {
                        Some(t) => match tokio::time::timeout(t, resolve).await {
                            Ok(r) => r,
                            Err(_) => Err(MetadataNotReady(format!(
                                "no peer sent the metadata within {}s (no peers yet or poorly seeded)",
                                t.as_secs()
                            ))
                            .into()),
                        },
                        None => resolve.await,
                    };
                    let resolved_magnet = match res {
                        Ok(r) => r,
                        Err(e) if job.is_cancelled() || is_metadata_wait(&e) => return Err(e),
                        Err(e) => {
                            return Err(MetadataNotReady(format!(
                                "couldn't get the metadata from peers yet: {e:#}"
                            ))
                            .into());
                        }
                    };

                    // Add back seen_peers into the peer stream, as we consumed some peers
                    // while resolving the magnet.
                    seen_peers = resolved_magnet.seen_peers.clone();
                    let peer_rx = Some(
                        merge_streams(
                            resolved_magnet.peer_rx,
                            futures::stream::iter(resolved_magnet.seen_peers),
                        )
                        .boxed(),
                    );
                    (resolved_magnet.metadata, peer_rx)
                }
            }
        };

        trace!("Torrent metadata: {:#?}", &metadata.info.info());

        let category = opts.torrent_category().unwrap_or_else(|e| {
            warn!("ignoring invalid category: {e:#}");
            crate::source_category::TorrentCategory {
                torznab: opts.torznab_category,
                ..Default::default()
            }
        });

        let only_files = compute_only_files(
            &metadata.info,
            opts.only_files,
            opts.only_files_regex,
            opts.list_only,
        )?;

        let output_folder = match (opts.output_folder, opts.sub_folder) {
            (None, None) => {
                let subfolder = self
                    .get_default_subfolder_for_torrent(&metadata.info, name.as_deref())?;
                // The folder named after the torrent is created on disk too, so it
                // gets the same cross-platform treatment as the files inside it.
                let mode = self.preferences.filename_sanitization();
                let subfolder = match subfolder {
                    Some(p)
                        if !opts.restored
                            && opts.adopt_foreign_incomplete.is_none()
                            && !mode.is_off() =>
                    {
                        Some(sanitize_relative_path(mode, &p))
                    }
                    other => other,
                };
                self.output_folder.join(subfolder.unwrap_or_default())
            }
            (Some(o), None) => PathBuf::from(o),
            (Some(_), Some(_)) => {
                bail!("you can't provide both output_folder and sub_folder")
            }
            (None, Some(s)) => self.output_folder.join(s),
        };

        if opts.list_only {
            return Ok(AddTorrentResponse::ListOnly(ListOnlyResponse {
                info_hash,
                info: metadata.info,
                only_files,
                output_folder,
                seen_peers,
                torrent_bytes: metadata.torrent_bytes,
            }));
        }

        // Transfer from another client: adopt its files before storage opens
        // them. Skipped if the torrent is already managed (the normal
        // AlreadyManaged response is returned below).
        let mut adopted_keep_final: std::collections::HashSet<usize> = Default::default();
        if let Some(mode) = opts.adopt_foreign_incomplete.as_deref() {
            match mode {
                "auto" | "qbit" | "qbittorrent" => {}
                other => bail!(
                    "adopt_foreign_incomplete: unsupported mode {other:?} (supported: auto)"
                ),
            }
            job.bail_if_cancelled()?;
            let already_managed = self
                .db
                .read()
                .torrents
                .values()
                .any(|t| t.info_hash() == info_hash);
            if !already_managed {
                job.set_stage(AddJobStage::Adopting);
                let files: Vec<crate::adopt::AdoptFile> = metadata
                    .file_infos
                    .iter()
                    .enumerate()
                    .filter(|(i, fi)| {
                        !fi.attrs.padding
                            && only_files.as_ref().map(|o| o.contains(i)).unwrap_or(true)
                    })
                    .map(|(i, fi)| crate::adopt::AdoptFile {
                        file_id: i,
                        rel: fi.relative_filename.clone(),
                        len: fi.len,
                        offset_in_torrent: fi.offset_in_torrent,
                    })
                    .collect();
                let all_rel: Vec<PathBuf> = metadata
                    .file_infos
                    .iter()
                    .map(|fi| fi.relative_filename.clone())
                    .collect();
                let ext = self.preferences.incomplete_extension();
                let lengths = metadata.info.lengths();
                let log_path: Option<PathBuf> = None;
                let info_hash_str = info_hash.as_string();
                let torrent_name = metadata.info.name().map(|n| n.to_string());
                let (keep, summary) = self.spawner.block_in_place(|| {
                    let plan = crate::adopt::plan_adoption(
                        &output_folder,
                        &files,
                        &all_rel,
                        &crate::adopt::AdoptPieces {
                            piece_len: lengths.default_piece_length() as u64,
                            total_len: lengths.total_length(),
                            hashes: metadata.info.info().pieces.as_ref(),
                        },
                        ext.as_deref(),
                    )?;
                    job.bail_if_cancelled()?;
                    crate::adopt::apply_adoption(
                        plan,
                        &output_folder,
                        ext.as_deref(),
                        log_path.as_deref(),
                        &info_hash_str,
                        torrent_name.as_deref(),
                    )
                })?;
                for (from, to, evidence) in &summary.renames {
                    let fname = |p: &Path| {
                        p.file_name()
                            .map(|f| f.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    };
                    self.events.emit(
                        crate::event_log::NewEvent::new(
                            crate::event_log::kind::ADOPTION,
                            crate::event_log::Severity::Info,
                            format!("Adopted partial file {} → {}", fname(from), fname(to)),
                        )
                        .torrent(crate::event_log::TorrentRef {
                            id: None,
                            info_hash: info_hash_str.clone(),
                            name: torrent_name.clone(),
                        })
                        .file(None, Some(to.to_string_lossy().into_owned()))
                        .details(serde_json::json!({
                            "from": from,
                            "to": to,
                            "output_folder": output_folder,
                            "evidence": evidence,
                        })),
                    );
                }
                job.set_adopt_summary(summary);
                adopted_keep_final = keep;
            }
        }

        let storage_factory = opts
            .storage_factory
            .take()
            .or_else(|| self.default_storage_factory.as_ref().map(|f| f.clone_box()))
            .unwrap_or_else(|| FilesystemStorageFactory::default().boxed());

        let id = if let Some(id) = opts.preferred_id {
            id
        } else if let Some(p) = self.persistence.as_ref() {
            p.next_id().await?
        } else {
            self.next_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        };

        // Wait for a blocking-I/O slot. These are held by hash checks of other
        // torrents, so on a busy server this can take a long time: report it.
        let semaphore = self.spawner.semaphore();
        let _permit = match semaphore.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                job.set_stage(AddJobStage::WaitingForServer);
                job.cancellable(async { Ok(semaphore.acquire_owned().await?) })
                    .await?
            }
        };
        job.bail_if_cancelled()?;

        // Commit in a separate task so that it can't be interrupted halfway
        // (e.g. in memory but not persisted) if the request is dropped. The
        // job's commit point decides atomically whether a cancel won.
        let this = self.clone();
        let job = job.clone();
        let commit = async move {
        let _permit = _permit;
        // NOTE: `id` may be re-allocated inside this block (see below), so the
        // block returns the final id; everything after it must use that one
        // (persisting under the stale id overwrote other torrents' entries).
        let (managed_torrent, metadata, id) = {
            let mut g = this.db.write();
            if let Some((id, handle)) = g.torrents.iter().find_map(|(eid, t)| {
                if t.info_hash() == info_hash
                    || (opts.preferred_id.is_some() && *eid == id)
                {
                    Some((*eid, t.clone()))
                } else {
                    None
                }
            }) {
                return Ok(AddTorrentResponse::AlreadyManaged(id, handle));
            }
            // The JSON persistence store derives next_id from what it has
            // persisted so far, so concurrent adds (or adds racing a torrent
            // that isn't persisted yet) get the same id. That used to return
            // AlreadyManaged for a *different* torrent and silently drop the
            // add. Allocate a free id under the db lock instead.
            let id = if opts.preferred_id.is_none()
                && (g.torrents.contains_key(&id) || this.pending.contains_id(id))
            {
                // Ids reserved by magnets still resolving metadata are taken too.
                let free = g
                    .torrents
                    .keys()
                    .copied()
                    .chain(this.pending.max_id())
                    .max()
                    .map(|m| m + 1)
                    .unwrap_or(0);
                debug!(requested = id, allocated = free, "torrent id already in use, allocating a new one");
                free
            } else {
                id
            };
            if let Some(existing) = g.torrents.get(&id) {
                bail!(
                    "torrent id {id} is already used by a different torrent {:?}",
                    existing.info_hash()
                );
            }
            if !job.try_commit(id) {
                bail!("add cancelled before the torrent was committed");
            }
            job.set_commit_step(
                "opening_files",
                this.spawner.semaphore().available_permits() == 0,
            );

            let span = debug_span!(parent: this.rs(), "torrent", id);
            let peer_opts = this.merge_peer_opts(opts.peer_opts);
            let metadata = Arc::new(metadata);
            let mut file_renames = opts.file_renames.clone().unwrap_or_default();
            // Make the file names safe on Windows, Linux and macOS before anything is
            // written. Restored torrents keep the names they were added with (their
            // renames are persisted), and adopting another client's files has to keep
            // that client's names to find them.
            if !opts.restored && opts.adopt_foreign_incomplete.is_none() {
                let mode = this.preferences.filename_sanitization();
                if !mode.is_off() {
                    let infos: Vec<(usize, PathBuf, bool)> = metadata
                        .file_infos
                        .iter()
                        .enumerate()
                        .map(|(i, fi)| (i, fi.relative_filename.clone(), fi.attrs.padding))
                        .collect();
                    let sanitized = sanitize_file_renames(mode, &infos, &file_renames);
                    let changed = sanitized
                        .iter()
                        .filter(|(id, p)| file_renames.get(id) != Some(p))
                        .count();
                    if changed > 0 {
                        debug!(
                            ?info_hash,
                            changed, "adjusted file names for cross-platform compatibility"
                        );
                    }
                    file_renames = sanitized;
                }
            }
            // A restored torrent's renames say where its files are (e.g. the extension
            // was already dropped on completion); adding it again would point at files
            // that don't exist.
            if let Some(ext) = this.preferences.incomplete_extension().filter(|_| !opts.restored) {
                let infos: Vec<(usize, PathBuf, bool)> = metadata
                    .file_infos
                    .iter()
                    .enumerate()
                    // Adopted files that already exist under their final name
                    // (e.g. another client's completed data) keep it.
                    .filter(|(i, _)| !adopted_keep_final.contains(i))
                    .map(|(i, fi)| (i, fi.relative_filename.clone(), fi.attrs.padding))
                    .collect();
                file_renames = apply_incomplete_suffix_to_renames(&infos, &file_renames, &ext);
            }

            let minfo = Arc::new(ManagedTorrentShared {
                id,
                span,
                info_hash,
                trackers: trackers.into_iter().collect(),
                spawner: this.spawner.clone(),
                peer_id: this.peer_id,
                storage_factory,
                options: ManagedTorrentOptions {
                    force_tracker_interval: opts.force_tracker_interval,
                    peer_connect_timeout: peer_opts.connect_timeout,
                    peer_read_write_timeout: peer_opts.read_write_timeout,
                    peer_max_request_window: peer_opts.max_request_window,
                    allow_overwrite: opts.overwrite,
                    output_folder: output_folder.clone(),
                    ratelimits: opts.ratelimits,
                    initial_peers: opts.initial_peers.clone().unwrap_or_default(),
                    peer_limit: opts.peer_limit.or_else(|| this.session_peer_limit()),
                    #[cfg(feature = "disable-upload")]
                    _disable_upload: this._disable_upload,
                },
                connector: this.connector.clone(),
                session: Arc::downgrade(&this),
                magnet_name: name,
                client_name_and_version: this.client_name_and_version.clone(),
                current_output_folder: RwLock::new(output_folder.clone()),
                file_renames: RwLock::new(file_renames),
                move_dest: RwLock::new(opts.move_dest.clone()),
                move_lock: Default::default(),
                category: RwLock::new(category),
                damage: Default::default(),
                runtime: Default::default(),
            });

            let initializing = Arc::new(TorrentStateInitializing::new(
                minfo.clone(),
                metadata.clone(),
                only_files.clone(),
                this.spawner
                    .block_in_place(|| minfo.storage_factory.create_and_init(&minfo, &metadata))?,
                false,
            ));
            let handle = Arc::new(ManagedTorrent {
                locked: RwLock::new(ManagedTorrentLocked {
                    paused: opts.paused,
                    state: ManagedTorrentState::Initializing(initializing),
                    only_files,
                }),
                state_change_notify: Notify::new(),
                shared: minfo,
                metadata: ArcSwapOption::new(Some(metadata.clone())),
            });

            g.add_torrent(handle.clone(), id);
            (handle, metadata, id)
        };

        job.set_commit_step("saving", this.spawner.semaphore().available_permits() == 0);
        if let Some(p) = this.persistence.as_ref()
            && let Err(e) = p.store(id, &managed_torrent).await
        {
            this.db.write().torrents.remove(&id);
            return Err(e);
        }

        job.set_commit_step("starting", this.spawner.semaphore().available_permits() == 0);
        let _e = managed_torrent.shared.span.clone().entered();

        managed_torrent
            .start(peer_rx, opts.paused)
            .context("error starting torrent")?;

        if let Some(name) = metadata.info.name() {
            info!(?name, "added torrent");
        }

        Ok(AddTorrentResponse::Added(id, managed_torrent))
        };
        tokio::spawn(commit.instrument(tracing::Span::current()))
            .await
            .context("add task panicked")?
    }

    pub fn get(&self, id: TorrentIdOrHash) -> Option<ManagedTorrentHandle> {
        match id {
            TorrentIdOrHash::Id(id) => self.db.read().torrents.get(&id).cloned(),
            TorrentIdOrHash::Hash(id) => self.db.read().torrents.iter().find_map(|(_, v)| {
                if v.info_hash() == id {
                    Some(v.clone())
                } else {
                    None
                }
            }),
        }
    }

    /// Remove a torrent (optionally deleting its files) and record it in the Events log
    /// as a library call. Prefer [`Self::delete_logged`] when the caller knows more.
    pub async fn delete(&self, id: TorrentIdOrHash, delete_files: bool) -> anyhow::Result<()> {
        self.delete_logged(id, delete_files, &crate::remove_policy::RemoveOrigin::library())
            .await
    }

    /// Remove a torrent and write a `torrent_removed` Events entry with the id, name,
    /// whether files were kept or deleted, and who/what triggered it.
    pub async fn delete_logged(
        &self,
        id: TorrentIdOrHash,
        delete_files: bool,
        origin: &crate::remove_policy::RemoveOrigin,
    ) -> anyhow::Result<()> {
        let handle = self.get(id).context("no such torrent")?;
        let name = handle.name();
        let tref = handle.shared().torrent_ref(name.clone());
        let tid = handle.id();
        let folder = handle.output_folder();
        drop(handle);
        let res = self.delete_quiet(id, delete_files).await;
        let files = if delete_files { "deleted" } else { "kept" };
        let details = origin.merge_into(serde_json::json!({
            "id": tid,
            "name": name,
            "files": files,
            "output_folder": folder.to_string_lossy(),
            "result": match (&res, delete_files) {
                (Ok(()), false) => "forgot".to_string(),
                (Ok(()), true) => "deleted_files".to_string(),
                (Err(e), _) => format!("error: {e:#}"),
            },
        }));
        let display = name.unwrap_or_else(|| tref.info_hash.clone());
        let (severity, msg) = match &res {
            Ok(()) if delete_files => (
                crate::event_log::Severity::Info,
                format!("Removed {display} and deleted its files ({})", origin.label()),
            ),
            Ok(()) => (
                crate::event_log::Severity::Info,
                format!("Removed {display}, files kept ({})", origin.label()),
            ),
            // The torrent is gone from the session but deleting files failed.
            Err(e) if !self.db.read().torrents.contains_key(&tid) => (
                crate::event_log::Severity::Error,
                format!(
                    "Removed {display}, but deleting its files failed: {e:#} ({})",
                    origin.label()
                ),
            ),
            Err(e) => (
                crate::event_log::Severity::Error,
                format!("Removing {display} failed: {e:#} ({})", origin.label()),
            ),
        };
        let kind = if res.is_ok() || !self.db.read().torrents.contains_key(&tid) {
            crate::event_log::kind::TORRENT_REMOVED
        } else {
            crate::event_log::kind::REMOVE_FAILED
        };
        self.events.emit(
            crate::event_log::NewEvent::new(kind, severity, msg)
                .torrent(tref)
                .details(details),
        );
        res
    }

    /// Remove without writing an Events entry: only for callers that write their own
    /// (richer) `torrent_removed` event, e.g. [`Self::remove_with_policy`].
    pub(crate) async fn delete_quiet(&self, id: TorrentIdOrHash, delete_files: bool) -> anyhow::Result<()> {
        let id = match id {
            TorrentIdOrHash::Id(id) => id,
            TorrentIdOrHash::Hash(h) => self
                .db
                .read()
                .torrents
                .values()
                .find_map(|v| {
                    if v.info_hash() == h {
                        Some(v.id())
                    } else {
                        None
                    }
                })
                .context("no such torrent in db")?,
        };
        let removed = self
            .db
            .write()
            .torrents
            .remove(&id)
            .with_context(|| format!("torrent with id {id} did not exist"))?;
        self.rules.forget(&removed.info_hash().as_string());

        if let Err(e) = removed.pause() {
            debug!("error pausing torrent before deletion: {e:#}")
        }

        let metadata = removed.metadata.load_full().expect("TODO");

        let storage = removed
            .with_state_mut(|s| match s.take() {
                ManagedTorrentState::Initializing(p) => p.files.take().ok(),
                ManagedTorrentState::Paused(p) => Some(p.files),
                ManagedTorrentState::Live(l) => l
                    .pause()
                    // inspect_err not available in 1.75
                    .map_err(|e| {
                        warn!(?id, "error pausing torrent: {e:#}");
                        e
                    })
                    .ok()
                    .map(|p| p.files),
                _ => None,
            })
            .map(Ok)
            .unwrap_or_else(|| {
                removed
                    .shared
                    .storage_factory
                    .create(removed.shared(), &metadata)
            });

        if let Some(p) = self.persistence.as_ref() {
            if let Err(e) = p.delete(id).await {
                error!(
                    ?id,
                    "error deleting torrent from persistence database: {e:#}"
                );
            } else {
                debug!(?id, "deleted torrent from persistence database")
            }
        }

        match (storage, delete_files) {
            (Err(e), true) => return Err(e).context("torrent deleted, but could not delete files"),
            (Ok(storage), true) => {
                debug!("will delete files");
                remove_files_and_dirs(
                    &metadata.file_infos,
                    &storage,
                    &removed.file_renames(),
                );
                if removed.shared().output_folder() != self.output_folder
                    && let Err(e) = storage.remove_directory_if_empty(Path::new(""))
                {
                    warn!(
                        ?id,
                        "error removing {:?}: {e:#}",
                        removed.shared().output_folder()
                    )
                }
            }
            (_, false) => {
                debug!("not deleting files")
            }
        };

        info!(id, "deleted torrent");
        Ok(())
    }

    /// Absolute on-disk paths (and sizes) that belong to the given files of the torrent:
    /// the path the torrent writes to plus the incomplete-extension variant. Files not
    /// present on disk are skipped. Never returns anything outside the output folder.
    fn owned_file_paths(
        handle: &ManagedTorrentHandle,
        file_ids: Option<&[usize]>,
        ext: Option<&str>,
    ) -> Vec<(PathBuf, u64)> {
        let folder = handle.output_folder();
        let infos = handle
            .with_metadata(|m| {
                m.file_infos
                    .iter()
                    .map(|fi| (fi.relative_filename.clone(), fi.attrs.padding))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for (id, (rel, padding)) in infos.iter().enumerate() {
            if *padding || file_ids.is_some_and(|ids| !ids.contains(&id)) {
                continue;
            }
            let rename = handle.shared().file_rename(id);
            for c in crate::remove_policy::file_candidates(rel, rename.as_deref(), ext) {
                let abs = folder.join(&c);
                if !seen.insert(abs.clone()) {
                    continue;
                }
                if let Ok(md) = std::fs::symlink_metadata(&abs)
                    && md.is_file()
                {
                    out.push((abs, md.len()));
                }
            }
        }
        out
    }

    /// Delete files returned by [`Self::owned_file_paths`] and then empty parent
    /// directories up to (not including) `folder`.
    fn delete_owned_paths(folder: &Path, paths: &[(PathBuf, u64)]) -> (Vec<String>, u64) {
        let mut deleted = Vec::new();
        let mut bytes = 0;
        let mut dirs = HashSet::new();
        for (p, len) in paths {
            match std::fs::remove_file(p) {
                Ok(()) => {
                    deleted.push(
                        p.strip_prefix(folder)
                            .unwrap_or(p)
                            .to_string_lossy()
                            .into_owned(),
                    );
                    bytes += len;
                    let mut d = p.parent();
                    while let Some(dir) = d {
                        if dir == folder || !dir.starts_with(folder) {
                            break;
                        }
                        dirs.insert(dir.to_path_buf());
                        d = dir.parent();
                    }
                }
                Err(e) => warn!(path=?p, "error deleting file: {e:#}"),
            }
        }
        let mut dirs: Vec<PathBuf> = dirs.into_iter().collect();
        dirs.sort_by_key(|d| std::cmp::Reverse(d.as_os_str().len()));
        for d in dirs {
            if std::fs::read_dir(&d).map(|mut r| r.next().is_none()).unwrap_or(false) {
                let _ = std::fs::remove_dir(&d);
            }
        }
        (deleted, bytes)
    }

    fn file_views(handle: &ManagedTorrentHandle) -> Vec<crate::remove_policy::FileView> {
        let progress = handle.stats().file_progress;
        handle
            .with_metadata(|m| {
                m.file_infos
                    .iter()
                    .enumerate()
                    .map(|(id, fi)| crate::remove_policy::FileView {
                        id,
                        length: fi.len,
                        have: progress.get(id).copied().unwrap_or(0),
                        padding: fi.attrs.padding,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Preview for the remove dialog.
    pub fn remove_preview(&self, ids: &[TorrentId]) -> crate::remove_policy::RemovePreview {
        let prefs = self.preferences.get();
        let items = ids
            .iter()
            .filter_map(|id| self.get(TorrentIdOrHash::Id(*id)))
            .map(|h| {
                let stats = h.stats();
                let complete = h.metadata.load().is_some() && stats.finished;
                let name = h.name().unwrap_or_else(|| h.info_hash().as_string());
                crate::remove_policy::preview_item(h.id(), name, complete, &Self::file_views(&h))
            })
            // Magnets still resolving metadata: incomplete, no files yet.
            .chain(ids.iter().filter(|id| self.get(TorrentIdOrHash::Id(**id)).is_none()).filter_map(|id| {
                self.pending.get(*id).map(|pm| {
                    crate::remove_policy::preview_item(pm.id, pm.display_name(), false, &[])
                })
            }))
            .collect();
        let actions = prefs
            .effective_actions()
            .iter()
            .map(completion_action_label)
            .collect();
        let mut p = crate::remove_policy::summarize_preview(
            prefs.remove_policy,
            prefs.confirm_remove,
            actions,
            items,
        );
        p.files_move_individually = prefs.move_mode == crate::session_preferences::MoveMode::Files;
        p
    }

    fn remove_details(
        out: &crate::remove_policy::RemoveOutcome,
        origin: &crate::remove_policy::RemoveOrigin,
    ) -> serde_json::Value {
        let files = match out.result.as_str() {
            "forgot" => "kept",
            "deleted_files" | "deleted_nothing_complete" => "deleted",
            "finished_and_removed" => "kept_complete_deleted_partial",
            _ => "unchanged",
        };
        let mut v = origin.merge_into(serde_json::to_value(out).unwrap_or_default());
        if let Some(o) = v.as_object_mut() {
            o.insert("files".into(), files.into());
        }
        v
    }

    fn emit_remove_event(
        &self,
        tref: crate::event_log::TorrentRef,
        severity: crate::event_log::Severity,
        kind: &'static str,
        message: String,
        details: serde_json::Value,
    ) {
        self.events.emit(
            crate::event_log::NewEvent::new(kind, severity, message)
                .torrent(tref)
                .details(details),
        );
    }

    /// Remove a torrent following a remove policy (explicit, or the saved default).
    /// "Finish what's done" runs in the background unless `wait` is set.
    pub async fn remove_with_policy(
        self: &Arc<Self>,
        id: TorrentIdOrHash,
        policy: Option<crate::remove_policy::RemovePolicy>,
        origin: &crate::remove_policy::RemoveOrigin,
        wait: bool,
    ) -> anyhow::Result<crate::remove_policy::RemoveOutcome> {
        let source = origin.label();
        use crate::remove_policy::{RemoveDecision, RemoveOutcome};
        let handle = self.get(id).context("no such torrent")?;
        let prefs = self.preferences.get();
        let policy = policy.unwrap_or(prefs.remove_policy);
        let tid = handle.id();
        if !self.finishing.lock().insert(tid) {
            bail!("torrent {tid} is already being finished/removed");
        }
        struct Unmark<'a>(&'a parking_lot::Mutex<HashSet<TorrentId>>, TorrentId, bool);
        impl Drop for Unmark<'_> {
            fn drop(&mut self) {
                if self.2 {
                    self.0.lock().remove(&self.1);
                }
            }
        }
        let mut unmark = Unmark(&self.finishing, tid, true);

        let stats = handle.stats();
        let complete = handle.metadata.load().is_some() && stats.finished;
        let name = handle.name().unwrap_or_else(|| handle.info_hash().as_string());
        let tref = handle.shared.torrent_ref(Some(name.clone()));
        let mut out = RemoveOutcome {
            id: tid,
            name,
            was_complete: complete,
            policy,
            ..Default::default()
        };
        let state = if complete { "complete" } else { "incomplete" };
        let ext = prefs.incomplete_extension_str().map(|s| s.to_owned());

        match policy.decide(complete) {
            RemoveDecision::Forget => {
                self.delete_quiet(TorrentIdOrHash::Id(tid), false).await?;
                out.result = "forgot".into();
                self.emit_remove_event(
                    tref,
                    crate::event_log::Severity::Info,
                    crate::event_log::kind::TORRENT_REMOVED,
                    format!("Removed {state} torrent, files kept ({source})"),
                    Self::remove_details(&out, origin),
                );
            }
            RemoveDecision::DeleteAll => {
                let folder = handle.output_folder();
                let paths = Self::owned_file_paths(&handle, None, ext.as_deref());
                self.delete_quiet(TorrentIdOrHash::Id(tid), false).await?;
                let (deleted, bytes) =
                    tokio::task::spawn_blocking(move || Self::delete_owned_paths(&folder, &paths))
                        .await?;
                out.result = "deleted_files".into();
                out.deleted_bytes = bytes;
                out.deleted_files = deleted;
                self.emit_remove_event(
                    tref,
                    crate::event_log::Severity::Info,
                    crate::event_log::kind::TORRENT_REMOVED,
                    format!(
                        "Removed {state} torrent and deleted {} file(s), {} ({source})",
                        out.deleted_files.len(),
                        crate::torrent_rules::fmt_bytes(out.deleted_bytes)
                    ),
                    Self::remove_details(&out, origin),
                );
            }
            RemoveDecision::FinishWhatsDone => {
                if !wait {
                    unmark.2 = false;
                    let session = self.clone();
                    let origin = origin.clone();
                    let o = out.clone();
                    tokio::spawn(async move {
                        let r = session.finish_and_remove(&handle, o, &origin).await;
                        session.finishing.lock().remove(&tid);
                        if let Err(e) = r {
                            warn!(id = tid, "finish-and-remove failed: {e:#}");
                        }
                    });
                    out.result = "finishing".into();
                    return Ok(out);
                }
                out = self.finish_and_remove(&handle, out, origin).await?;
            }
        }
        drop(unmark);
        Ok(out)
    }

    async fn finish_and_remove(
        self: &Arc<Self>,
        handle: &ManagedTorrentHandle,
        mut out: crate::remove_policy::RemoveOutcome,
        origin: &crate::remove_policy::RemoveOrigin,
    ) -> anyhow::Result<crate::remove_policy::RemoveOutcome> {
        let source = origin.label();
        let tid = handle.id();
        let tref = handle.shared.torrent_ref(Some(out.name.clone()));
        let prefs = self.preferences.get();
        let ext = prefs.incomplete_extension_str().map(|s| s.to_owned());
        let result: anyhow::Result<()> = async {
            let _op = handle
                .shared
                .runtime
                .begin_op(crate::torrent_status::ActiveOp::FinishingRemoval);
            if handle.metadata.load().is_none() {
                // Nothing known about the files: nothing can be complete.
                self.delete_quiet(TorrentIdOrHash::Id(tid), false).await?;
                out.result = "deleted_nothing_complete".into();
                return Ok(());
            }
            if !handle.is_paused() || handle.shared.runtime.queue_held() {
                self.pause(handle)
                    .await
                    .context("could not pause the torrent before finishing")?;
            }
            let files = Self::file_views(handle);
            let (complete, partial) = crate::remove_policy::split_files(&files);
            let folder = handle.output_folder();
            if complete.is_empty() {
                let paths = Self::owned_file_paths(handle, None, ext.as_deref());
                self.delete_quiet(TorrentIdOrHash::Id(tid), false).await?;
                let f = folder.clone();
                let (deleted, bytes) =
                    tokio::task::spawn_blocking(move || Self::delete_owned_paths(&f, &paths)).await?;
                out.deleted_files = deleted;
                out.deleted_bytes = bytes;
                out.result = "deleted_nothing_complete".into();
                return Ok(());
            }
            let keep: HashSet<usize> = complete.iter().copied().collect();
            self.update_only_files(handle, &keep)
                .await
                .context("could not deselect incomplete files")?;
            let paths = Self::owned_file_paths(handle, Some(&partial), ext.as_deref());
            let f = folder.clone();
            let (deleted, bytes) =
                tokio::task::spawn_blocking(move || Self::delete_owned_paths(&f, &paths)).await?;
            out.deleted_files = deleted;
            out.deleted_bytes = bytes;
            out.kept_files = complete.len();
            let actions = prefs.effective_actions();
            out.actions_run = self
                .run_completion_actions_inner(handle, &prefs, actions, true)
                .await?;
            let final_folder = handle.output_folder();
            out.final_folder = Some(final_folder.to_string_lossy().into_owned());
            // Moving the torrent reopens (creates) every file at the new
            // location, including the deselected ones: collect the torrent's
            // own names for them that are empty there, and clean them up
            // after forgetting (never non-empty files).
            let leftovers: Vec<(PathBuf, u64)> =
                Self::owned_file_paths(handle, Some(&partial), ext.as_deref())
                    .into_iter()
                    .filter(|(_, len)| *len == 0)
                    .collect();
            self.delete_quiet(TorrentIdOrHash::Id(tid), false).await?;
            if !leftovers.is_empty() {
                let f = final_folder.clone();
                let (removed, _) = tokio::task::spawn_blocking(move || {
                    let still_empty: Vec<(PathBuf, u64)> = leftovers
                        .into_iter()
                        .filter(|(p, _)| std::fs::metadata(p).map(|m| m.len() == 0).unwrap_or(false))
                        .collect();
                    Self::delete_owned_paths(&f, &still_empty)
                })
                .await?;
                debug!(id = tid, ?removed, "removed empty placeholders of unfinished files");
            }
            out.result = "finished_and_removed".into();
            Ok(())
        }
        .await;

        match result {
            Ok(()) => {
                let msg = if out.result == "deleted_nothing_complete" {
                    format!(
                        "Finish what's done: no file was complete, deleted all partial data ({} file(s), {}) and removed ({source})",
                        out.deleted_files.len(),
                        crate::torrent_rules::fmt_bytes(out.deleted_bytes)
                    )
                } else {
                    format!(
                        "Finished what's done and removed: kept {} complete file(s){}, deleted {} partial file(s) ({}), actions: {} ({source})",
                        out.kept_files,
                        out.final_folder
                            .as_deref()
                            .map(|f| format!(" in {f}"))
                            .unwrap_or_default(),
                        out.deleted_files.len(),
                        crate::torrent_rules::fmt_bytes(out.deleted_bytes),
                        if out.actions_run.is_empty() {
                            "none configured".to_string()
                        } else {
                            out.actions_run.join("; ")
                        }
                    )
                };
                self.emit_remove_event(
                    tref,
                    crate::event_log::Severity::Info,
                    crate::event_log::kind::TORRENT_REMOVED,
                    msg,
                    Self::remove_details(&out, origin),
                );
                Ok(out)
            }
            Err(e) => {
                let note = format!("finish-and-remove failed: {e:#}");
                handle.shared.runtime.set_attention(Some(note.clone()));
                out.result = "failed".into();
                self.emit_remove_event(
                    tref,
                    crate::event_log::Severity::Error,
                    crate::event_log::kind::REMOVE_FAILED,
                    format!(
                        "Finish what's done failed; torrent kept (deleted {} partial file(s), {} before the failure): {e:#} ({source})",
                        out.deleted_files.len(),
                        crate::torrent_rules::fmt_bytes(out.deleted_bytes)
                    ),
                    Self::remove_details(&out, origin),
                );
                Err(e)
            }
        }
    }

    /// `GET /torrents/{id}/rules` view.
    pub fn torrent_rules_view(
        &self,
        handle: &ManagedTorrentHandle,
    ) -> crate::torrent_rules::TorrentRulesView {
        let prefs = self.preferences.get();
        let hash = handle.info_hash().as_string();
        let entry = self.rules.get(&hash);
        let eff = prefs.rules.with_override(&entry.override_.unwrap_or_default());
        let stats = handle.stats();
        let obs = crate::torrent_rules::Observation {
            live: matches!(stats.state, crate::torrent_state::stats::TorrentStatsState::Live),
            finished: handle.metadata.load().is_some() && stats.finished,
            progress_bytes: stats.progress_bytes,
            total_bytes: stats.total_bytes,
            uploaded_delta: 0,
            now_unix: unix_now(),
        };
        crate::torrent_rules::TorrentRulesView {
            global: prefs.rules,
            override_: entry.override_,
            effective: eff,
            ratio: crate::torrent_rules::ratio(&entry.counters, stats.total_bytes),
            status: crate::torrent_rules::status_lines(&eff, &entry.counters, &obs),
            warnings: eff.delete_warnings(prefs.remove_policy),
            counters: entry.counters,
        }
    }

    /// Picker order for a torrent from global + per-torrent download order settings.
    pub(crate) fn download_piece_order(
        &self,
        info_hash: &str,
        files: &crate::type_aliases::FileInfos,
    ) -> Vec<usize> {
        let g = self.preferences.get().download_order;
        let t = self.rules.get(info_hash).download_order.unwrap_or_default();
        crate::download_order::compute_piece_order(files, &g, &t)
    }

    fn refresh_piece_order(&self, handle: &ManagedTorrentHandle) {
        if let Some(live) = handle.live() {
            let order = self.download_piece_order(
                &handle.info_hash().as_string(),
                &live.metadata.file_infos,
            );
            live.set_piece_order(order);
        }
    }

    pub fn download_order_view(
        &self,
        handle: &ManagedTorrentHandle,
    ) -> anyhow::Result<crate::download_order::DownloadOrderView> {
        use crate::download_order as d;
        let g = self.preferences.get().download_order;
        let t = self
            .rules
            .get(&handle.info_hash().as_string())
            .download_order
            .unwrap_or_default();
        let e = d::effective(&g, &t);
        let files = handle.with_metadata(|m| {
            m.file_infos
                .iter()
                .enumerate()
                .filter(|(_, fi)| !fi.attrs.padding)
                .map(|(id, fi)| {
                    let (seq, fl) = d::effective_file(&e, &t, id);
                    d::FileOrderView {
                        id,
                        name: handle
                            .shared()
                            .file_rename(id)
                            .unwrap_or_else(|| fi.relative_filename.clone())
                            .to_string_lossy()
                            .into_owned(),
                        sequential: seq,
                        first_last_first: fl,
                        override_: t.files.get(&id).copied().unwrap_or_default(),
                    }
                })
                .collect::<Vec<_>>()
        })?;
        Ok(d::DownloadOrderView {
            global: g,
            summary: d::summary(&e, t.files.len()),
            torrent: t,
            effective: e,
            files,
        })
    }

    pub fn set_download_order(
        &self,
        handle: &ManagedTorrentHandle,
        patch: &crate::download_order::DownloadOrderPatch,
    ) -> anyhow::Result<crate::download_order::DownloadOrderView> {
        let file_count = handle.with_metadata(|m| m.file_infos.len())?;
        let hash = handle.info_hash().as_string();
        let mut cur = self.rules.get(&hash).download_order.unwrap_or_default();
        patch.apply(&mut cur, file_count)?;
        self.rules.with_entry(&hash, |e| {
            e.download_order = (!cur.is_empty()).then_some(cur);
        });
        self.rules.save_if_dirty();
        self.refresh_piece_order(handle);
        self.download_order_view(handle)
    }

    fn start_rules_manager(self: &Arc<Self>) {
        self.spawn(
            debug_span!(parent: self.rs(), "rules_manager"),
            "rules_manager",
            {
                let s = Arc::downgrade(self);
                async move {
                    let mut last = std::time::Instant::now();
                    let mut last_save = std::time::Instant::now();
                    loop {
                        tokio::time::sleep(Duration::from_secs(RULES_TICK_SECS)).await;
                        let Some(s) = s.upgrade() else {
                            return Ok(());
                        };
                        let now = std::time::Instant::now();
                        let dt = now.duration_since(last).as_secs().min(RULES_TICK_SECS * 6);
                        last = now;
                        let fired = s.rules_tick(dt);
                        if fired || now.duration_since(last_save) >= Duration::from_secs(60) {
                            let r = s.rules.clone();
                            let _ = tokio::task::spawn_blocking(move || r.save_if_dirty()).await;
                            last_save = now;
                        }
                    }
                }
            },
        )
    }

    /// One pass of the rules engine. Returns true if any rule fired.
    fn rules_tick(self: &Arc<Self>, dt: u64) -> bool {
        use crate::torrent_rules::{RuleAction, evaluate};
        let prefs = self.preferences.get();
        let torrents: Vec<ManagedTorrentHandle> =
            self.db.read().torrents.values().cloned().collect();
        let present: HashSet<String> = torrents.iter().map(|t| t.info_hash().as_string()).collect();
        self.rules.retain(&present);
        let now_unix = unix_now();
        let mut any = false;
        for t in torrents {
            if self.finishing.lock().contains(&t.id()) {
                continue;
            }
            let hash = t.info_hash().as_string();
            let entry = self.rules.get(&hash);
            let eff = prefs.rules.with_override(&entry.override_.unwrap_or_default());
            let stats = t.stats();
            let live_state = t.live();
            let uploaded_delta = {
                let mut g = self.rules.last_uploaded.lock();
                let cur = stats.uploaded_bytes;
                match g.insert(hash.clone(), cur) {
                    Some(prev) if cur >= prev => cur - prev,
                    _ => cur,
                }
            };
            let obs = crate::torrent_rules::Observation {
                live: live_state.is_some() && !t.shared.runtime.queue_held(),
                finished: t.metadata.load().is_some() && stats.finished,
                progress_bytes: stats.progress_bytes,
                total_bytes: stats.total_bytes,
                uploaded_delta,
                now_unix,
            };
            let res = self
                .rules
                .with_entry(&hash, |e| evaluate(&eff, &mut e.counters, &obs, dt));

            if res.progressed
                && t.shared
                    .runtime
                    .attention()
                    .is_some_and(|n| n.starts_with("stalled"))
            {
                t.shared.runtime.set_attention(None);
            }

            if let Some(live) = live_state.as_ref() {
                match res.upload_cap_bps {
                    Some(bps) => {
                        if live.upload_limit_bps() != Some(bps) {
                            live.set_upload_limit_bps(Some(bps));
                            self.rules.capped.lock().insert(hash.clone(), bps);
                        }
                    }
                    None => {
                        if self.rules.capped.lock().remove(&hash).is_some() {
                            live.set_upload_limit_bps(
                                t.shared.options.ratelimits.upload_bps.map(|v| v.get()),
                            );
                        }
                    }
                }
            }

            for f in res.firings {
                any = true;
                let action_text = f
                    .action
                    .map(|a| a.label().to_string())
                    .unwrap_or_else(|| "upload capped".into());
                let rule = match f.rule {
                    crate::torrent_rules::RuleKind::Stalled => "stalled",
                    crate::torrent_rules::RuleKind::Seeding => "seeding limit",
                    crate::torrent_rules::RuleKind::SpeedWindow => "full-speed window",
                };
                info!(id = t.id(), rule, action = %action_text, reason = %f.reason, "rule fired");
                self.events.emit(
                    crate::event_log::NewEvent::new(
                        crate::event_log::kind::RULE_FIRED,
                        if f.action.is_none() {
                            crate::event_log::Severity::Info
                        } else {
                            crate::event_log::Severity::Warning
                        },
                        format!("Rule \"{rule}\": {} → {action_text}", f.reason),
                    )
                    .torrent(t.shared.torrent_ref(t.name()))
                    .details(serde_json::json!({
                        "rule": f.rule,
                        "action": f.action,
                        "reason": f.reason,
                    })),
                );
                let Some(action) = f.action else { continue };
                match action {
                    RuleAction::Flag => {
                        t.shared
                            .runtime
                            .set_attention(Some(format!("stalled: {}", f.reason.to_lowercase())));
                    }
                    RuleAction::Pause => {
                        let s = self.clone();
                        let t = t.clone();
                        tokio::spawn(async move {
                            if let Err(e) = s.pause(&t).await {
                                warn!(id = t.id(), "rule: error pausing: {e:#}");
                            }
                        });
                    }
                    other => {
                        let policy = other.remove_policy(prefs.remove_policy);
                        let s = self.clone();
                        let id = t.id();
                        let origin =
                            crate::remove_policy::RemoveOrigin::automation(format!("rule: {rule}"));
                        tokio::spawn(async move {
                            if let Err(e) = s
                                .remove_with_policy(TorrentIdOrHash::Id(id), policy, &origin, true)
                                .await
                            {
                                warn!(id, "rule: error removing: {e:#}");
                            }
                        });
                    }
                }
            }
        }
        any
    }

    pub fn make_peer_rx_managed_torrent(
        self: &Arc<Self>,
        t: &Arc<ManagedTorrent>,
        announce: bool,
    ) -> Option<PeerStream> {
        let is_private = t.with_metadata(|m| m.info.info().private).unwrap_or(false);
        self.make_peer_rx(
            t.info_hash(),
            t.shared().trackers.iter().cloned().collect(),
            announce,
            t.shared().options.force_tracker_interval,
            t.shared().options.initial_peers.clone(),
            is_private,
        )
    }

    // Get a peer stream from both DHT and trackers.
    fn make_peer_rx(
        self: &Arc<Self>,
        info_hash: Id20,
        mut trackers: Vec<url::Url>,
        announce: bool,
        force_tracker_interval: Option<Duration>,
        initial_peers: Vec<SocketAddr>,
        is_private: bool,
    ) -> Option<PeerStream> {
        let dht_rx = if is_private {
            None
        } else {
            self.dht.as_ref().map(|dht| {
                dht.get_peers(info_hash, if announce { self.announce_port } else { None })
            })
        };

        let lsd_rx = if is_private {
            None
        } else {
            self.lsd.as_ref().map(|lsd| {
                lsd.announce(info_hash, if announce { self.announce_port } else { None })
            })
        };

        if self.disable_trackers {
            trackers.clear();
        }

        if is_private && trackers.len() > 1 {
            warn!(
                ?info_hash,
                "private trackers are not fully implemented, so using only the first tracker"
            );
            trackers.truncate(1);
        } else if !self.disable_trackers {
            trackers.extend(self.trackers.iter().cloned());
        }

        let tracker_rx_stats = PeerRxTorrentInfo {
            info_hash,
            session: self.clone(),
        };
        let tracker_rx = TrackerComms::start(
            info_hash,
            self.peer_id,
            trackers.into_iter().collect(),
            Box::new(tracker_rx_stats),
            force_tracker_interval,
            self.announce_port().unwrap_or(4240),
            self.reqwest_client.clone(),
            self.udp_tracker_client.clone(),
        );

        let initial_peers_rx = if initial_peers.is_empty() {
            None
        } else {
            Some(futures::stream::iter(initial_peers))
        };
        merge_two_optional_streams(
            merge_two_optional_streams(
                merge_two_optional_streams(dht_rx, tracker_rx),
                initial_peers_rx,
            ),
            lsd_rx,
        )
    }

    /// Write a torrent's category to the session store.
    pub(crate) async fn persist_category(&self, handle: &ManagedTorrentHandle) {
        self.try_update_persistence_metadata(handle).await
    }

    /// Edit a torrent's category (`POST /torrents/{id}/category`). Only future
    /// organizing / completion actions see the change; nothing is moved now.
    pub async fn set_category(
        &self,
        handle: &ManagedTorrentHandle,
        update: &crate::source_category::CategoryUpdate,
    ) -> anyhow::Result<crate::source_category::TorrentCategory> {
        let old = handle.category();
        let new = update.apply(&old)?;
        if new == old {
            return Ok(new);
        }
        handle.set_category(new.clone());
        self.try_update_persistence_metadata(handle).await;
        self.emit_category_event(handle.shared.torrent_ref(handle.name()), &old, &new);
        Ok(new)
    }

    pub(crate) fn emit_category_event(
        &self,
        tref: crate::event_log::TorrentRef,
        old: &crate::source_category::TorrentCategory,
        new: &crate::source_category::TorrentCategory,
    ) {
        use crate::event_log::{NewEvent, Severity, kind};
        let show = |c: &crate::source_category::TorrentCategory| {
            let label = c.label().unwrap_or_else(|| "none".to_owned());
            match c.effective_torznab() {
                Some(n) => format!("{label} (Torznab {n})"),
                None => label,
            }
        };
        self.events.emit(
            NewEvent::new(
                kind::CATEGORY_CHANGED,
                Severity::Info,
                format!("Category changed: {} -> {}", show(old), show(new)),
            )
            .details(serde_json::json!({
                "old": old,
                "new": new,
                "old_label": old.label(),
                "new_label": new.label(),
                "effective_torznab": new.effective_torznab(),
            }))
            .torrent(tref),
        );
    }

    async fn try_update_persistence_metadata(&self, handle: &ManagedTorrentHandle) {
        if let Some(p) = self.persistence.as_ref()
            && let Err(e) = p.update_metadata(handle.id(), handle).await
        {
            warn!(storage=?p, error=?e, "error updating metadata")
        }
    }

    pub fn preferences(&self) -> SessionPreferences {
        self.preferences.get()
    }

    pub fn session_peer_limit(&self) -> Option<usize> {
        match self.peer_limit.load(std::sync::atomic::Ordering::Relaxed) {
            0 => None,
            n => Some(n),
        }
    }

    pub fn set_session_peer_limit(&self, limit: Option<usize>) {
        self.peer_limit
            .store(limit.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
    }

    pub async fn update_preferences(&self, prefs: SessionPreferences) -> anyhow::Result<()> {
        self.set_session_peer_limit(prefs.peer_limit);
        let cap = crate::session_preferences::event_log_cap_bytes(prefs.event_log_max_mb);
        let order_changed = self.preferences.get().download_order != prefs.download_order;
        self.preferences.update(prefs).await?;
        if order_changed {
            let torrents: Vec<ManagedTorrentHandle> =
                self.db.read().torrents.values().cloned().collect();
            for t in &torrents {
                self.refresh_piece_order(t);
            }
        }
        let events = self.events.clone();
        let _ = crate::event_log::off_runtime(move || events.set_cap(cap)).await;
        Ok(())
    }


    pub async fn reload_preferences(&self) -> anyhow::Result<SessionPreferences> {
        let prefs = self.preferences.reload_from_disk().await?;
        self.set_session_peer_limit(prefs.peer_limit);
        self.events
            .set_cap(crate::session_preferences::event_log_cap_bytes(prefs.event_log_max_mb));
        Ok(prefs)
    }

    pub fn preferences_path(&self) -> &std::path::Path {
        self.preferences.path()
    }

    pub fn admin_path(&self) -> &std::path::Path {
        self.admin.path()
    }

    pub fn admin_config(&self) -> crate::session_admin::AdminConfig {
        self.admin.get()
    }

    pub async fn update_admin_config(
        &self,
        patch: crate::session_admin::AdminConfigUpdate,
    ) -> anyhow::Result<crate::session_admin::AdminConfig> {
        self.admin.apply_update(patch).await
    }

    pub async fn set_ratelimits_persistent(&self, config: LimitsConfig) -> anyhow::Result<()> {
        self.ratelimits.set_upload_bps(config.upload_bps);
        self.ratelimits.set_download_bps(config.download_bps);
        save_persisted_limits(&self.limits_path, &config).await
    }


    /// Called when a torrent finishes downloading selected files.
    /// Runs the ordered completion-action pipeline (see SessionPreferences::effective_actions).
    pub fn on_torrent_finished(self: &Arc<Self>, handle: &ManagedTorrentHandle) {
        let prefs = self.preferences.get();
        let actions = prefs.effective_actions();
        if actions.is_empty() {
            return;
        }
        let session = self.clone();
        let handle = handle.clone();
        tokio::spawn(async move {
            session.run_completion_actions(&handle, &prefs, actions).await;
        });
    }

    async fn run_completion_actions(
        self: &Arc<Self>,
        handle: &ManagedTorrentHandle,
        prefs: &SessionPreferences,
        actions: Vec<CompletionAction>,
    ) {
        let _ = self
            .run_completion_actions_inner(handle, prefs, actions, false)
            .await;
    }

    /// Run the completion pipeline. `strict`: stop at the first failing action and return
    /// its error (used by finish-and-remove); otherwise failures are logged and skipped.
    /// Returns a description of each action that ran successfully.
    async fn run_completion_actions_inner(
        self: &Arc<Self>,
        handle: &ManagedTorrentHandle,
        prefs: &SessionPreferences,
        actions: Vec<CompletionAction>,
        strict: bool,
    ) -> anyhow::Result<Vec<String>> {
        let id = handle.id();
        let info_hash = handle.info_hash().as_string();
        let name = handle.name().unwrap_or_else(|| info_hash.clone());
        let mut done = Vec::new();
        // The incomplete extension comes off before anything moves, so the destination
        // is checked for name clashes under the final names.
        let actions = drop_ext_before_moves(actions);

        for action in actions {
            // Refresh folder each step — prior actions may have relocated.
            let output_folder = handle.output_folder();
            let category = handle.category();
            let opt = |v: Option<String>| v.unwrap_or_default();
            let env = [
                ("RQBIT_TORRENT_ID", id.to_string()),
                ("RQBIT_INFO_HASH", info_hash.clone()),
                ("RQBIT_NAME", name.clone()),
                (
                    "RQBIT_OUTPUT_FOLDER",
                    output_folder.to_string_lossy().into_owned(),
                ),
                ("RQBIT_CATEGORY", opt(category.label())),
                ("RQBIT_CATEGORY_SOURCE", opt(category.source.clone())),
                ("RQBIT_CATEGORY_ID", opt(category.id.clone())),
                (
                    "RQBIT_TORZNAB_CATEGORY",
                    opt(category.effective_torznab().map(|n| n.to_string())),
                ),
            ];
            let (label, result): (String, anyhow::Result<()>) = match action {
                CompletionAction::DropIncompleteExt => {
                    let Some(ext) = prefs.incomplete_extension_str().map(|s| s.to_owned()) else {
                        warn!(id, "DropIncompleteExt skipped: incomplete_extension not set");
                        continue;
                    };
                    let handle2 = handle.clone();
                    let ext2 = ext.clone();
                    let r = tokio::task::spawn_blocking(move || {
                        drop_incomplete_extension(&handle2, &ext2)
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("join error: {e}"))
                    .and_then(|r| r);
                    (format!("drop incomplete extension {ext}"), r)
                }
                CompletionAction::Organize => {
                    let handle2 = handle.clone();
                    let prefs2 = prefs.clone();
                    let default_root = self.output_folder.clone();
                    let r = tokio::task::spawn_blocking(move || {
                        auto_organize_torrent(&handle2, &prefs2, default_root)
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("join error: {e}"))
                    .and_then(|r| r);
                    self.emit_move_event(handle, "auto-organize", &r);
                    match r {
                        Ok(rep) => (format!("organize -> {:?}", rep.output_folder), Ok(())),
                        Err(e) => ("organize".to_string(), Err(e)),
                    }
                }
                CompletionAction::Move { path, copy } => {
                    let base = PathBuf::from(&path);
                    let handle2 = handle.clone();
                    let r = tokio::task::spawn_blocking(move || {
                        // Always `<path>/<TorrentName>` for a multi-file torrent (or the
                        // folder its files were already being moved into one by one).
                        let dest = match (!copy)
                            .then(|| handle2.shared.move_dest.read().clone())
                            .flatten()
                        {
                            Some(d) => d,
                            None => handle2.into_destination(&base)?,
                        };
                        handle2.relocate_output(dest, copy)
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("join error: {e}"))
                    .and_then(|r| r);
                    self.emit_move_event(handle, "completion action", &r);
                    (
                        format!("{} to {path}", if copy { "copy" } else { "move" }),
                        r.map(|_| ()),
                    )
                }
                CompletionAction::Shell { command } => {
                    if strict {
                        let r = run_shell_hook_checked(&command, &env).await;
                        (format!("shell: {command}"), r)
                    } else {
                        run_shell_hook_async(&command, &env).await;
                        (format!("shell: {command}"), Ok(()))
                    }
                }
            };
            match result {
                Ok(()) => {
                    info!(id, action = %label, "completion action finished");
                    self.try_update_persistence_metadata(handle).await;
                    done.push(label);
                }
                Err(e) => {
                    warn!(error=?e, id, action = %label, "completion action failed");
                    if strict {
                        return Err(e.context(format!("completion action \"{label}\" failed")));
                    }
                }
            }
        }
        Ok(done)
    }

    pub async fn rename_file(
        &self,
        handle: &ManagedTorrentHandle,
        file_id: usize,
        new_relative_path: PathBuf,
    ) -> anyhow::Result<()> {
        let path = new_relative_path;
        tokio::task::spawn_blocking({
            let handle = handle.clone();
            move || handle.rename_file(file_id, path)
        })
        .await
        .map_err(|e| anyhow::anyhow!(e))??;
        self.try_update_persistence_metadata(handle).await;
        Ok(())
    }

    /// Manual move. `into`: `destination` is the folder to put the torrent in (a
    /// multi-file torrent goes to `<destination>/<TorrentName>`); otherwise it is the
    /// torrent's folder itself.
    pub async fn relocate_torrent(
        &self,
        handle: &ManagedTorrentHandle,
        destination: PathBuf,
        copy: bool,
        into: bool,
    ) -> anyhow::Result<crate::torrent_state::RelocateReport> {
        let r = tokio::task::spawn_blocking({
            let handle = handle.clone();
            move || {
                let dest = if into {
                    handle.into_destination(&destination)?
                } else {
                    destination
                };
                handle.relocate_output(dest, copy)
            }
        })
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
        // Saved even after a failure halfway: the torrent knows where each file is.
        self.try_update_persistence_metadata(handle).await;
        self.emit_move_event(handle, "manual move", &r);
        r
    }

    fn emit_move_event(
        &self,
        handle: &ManagedTorrentHandle,
        why: &str,
        r: &anyhow::Result<crate::torrent_state::RelocateReport>,
    ) {
        use crate::event_log::{NewEvent, Severity, kind};
        let tref = handle.shared.torrent_ref(handle.name());
        let ev = match r {
            Ok(rep) if rep.method == crate::relocate::MoveMethod::None && rep.from == rep.output_folder => return,
            Ok(rep) => NewEvent::new(
                kind::TORRENT_MOVED,
                Severity::Info,
                format!(
                    "{} to {} ({}, {}; {why})",
                    if rep.copy { "Copied" } else { "Moved" },
                    rep.output_folder.display(),
                    if rep.whole_folder { "whole folder" } else { "file by file" },
                    match rep.method {
                        crate::relocate::MoveMethod::Rename => "rename",
                        crate::relocate::MoveMethod::Copy => "verified copy",
                        crate::relocate::MoveMethod::None => "nothing to move",
                    }
                ),
            )
            .details(serde_json::to_value(rep).unwrap_or_default()),
            Err(e) => NewEvent::new(
                kind::MOVE_FAILED,
                Severity::Warning,
                format!("Move failed ({why}): {e:#}"),
            ),
        };
        self.events.emit(ev.torrent(tref));
    }

    /// Files that just finished. With "Move files individually as they complete", each
    /// moves into `<destination>/<TorrentName>/<subpath>` now; the torrent keeps
    /// downloading the rest and seeding these from there.
    pub(crate) async fn on_files_finished(
        self: &Arc<Self>,
        handle: &ManagedTorrentHandle,
        file_ids: Vec<usize>,
    ) {
        if file_ids.is_empty() || !self.preferences.move_files_individually() {
            return;
        }
        let prefs = self.preferences.get();
        let default_root = self.output_folder.clone();
        let handle2 = handle.clone();
        let r = tokio::task::spawn_blocking(move || -> anyhow::Result<(PathBuf, Vec<PathBuf>, Vec<String>)> {
            let Some(base) = completion_move_base(&prefs, &handle2, default_root) else {
                return Ok((PathBuf::new(), vec![], vec![]));
            };
            let existing = handle2.shared.move_dest.read().clone();
            let dest = match existing {
                Some(d) => d,
                None => pick_torrent_dest(&handle2, handle2.into_destination(&base)?, prefs.incomplete_extension_str()),
            };
            let mut moved = Vec::new();
            let mut errors = Vec::new();
            for fid in file_ids {
                match handle2.move_finished_file(fid, &dest, prefs.incomplete_extension_str()) {
                    Ok(Some(p)) => moved.push(p),
                    Ok(None) => {}
                    Err(e) => errors.push(format!("file {fid}: {e:#}")),
                }
            }
            Ok((dest, moved, errors))
        })
        .await
        .map_err(|e| anyhow::anyhow!("join error: {e}"))
        .and_then(|r| r);
        use crate::event_log::{NewEvent, Severity, kind};
        let tref = handle.shared.torrent_ref(handle.name());
        match r {
            Ok((dest, moved, errors)) => {
                if !moved.is_empty() {
                    self.try_update_persistence_metadata(handle).await;
                    let names: Vec<String> = moved
                        .iter()
                        .map(|p| p.strip_prefix(&dest).unwrap_or(p).display().to_string())
                        .collect();
                    info!(id = handle.id(), ?dest, files = ?names, "moved finished file(s)");
                    self.events.emit(
                        NewEvent::new(
                            kind::TORRENT_MOVED,
                            Severity::Info,
                            format!(
                                "Moved {} finished file(s) to {} (individual mode): {}",
                                moved.len(),
                                dest.display(),
                                names.join(", ")
                            ),
                        )
                        .torrent(tref.clone()),
                    );
                }
                for e in errors {
                    warn!(id = handle.id(), "moving a finished file: {e}");
                    self.events.emit(
                        NewEvent::new(
                            kind::MOVE_FAILED,
                            Severity::Warning,
                            format!("Finished file not moved (stays where it is): {e}"),
                        )
                        .torrent(tref.clone()),
                    );
                }
            }
            Err(e) => warn!(id = handle.id(), "moving finished files: {e:#}"),
        }
    }

    pub async fn pause(&self, handle: &ManagedTorrentHandle) -> anyhow::Result<()> {
        if handle.shared.runtime.queue_held() {
            // Queued torrents are already stopped; pausing makes it a user pause.
            handle.shared.runtime.set_queue_held(false);
            self.try_update_persistence_metadata(handle).await;
            return Ok(());
        }
        handle.pause()?;
        self.try_update_persistence_metadata(handle).await;
        Ok(())
    }

    /// Force a full recheck of all pieces (like qBittorrent's "Force recheck").
    pub async fn force_recheck(self: &Arc<Self>, handle: &ManagedTorrentHandle) -> anyhow::Result<()> {
        let user_paused = handle.is_paused();
        handle.prepare_recheck()?;
        info!(id = handle.id(), "full recheck requested");
        self.events.emit(
            crate::event_log::NewEvent::new(
                crate::event_log::kind::RECHECK,
                crate::event_log::Severity::Info,
                "Full recheck requested",
            )
            .torrent(handle.shared.torrent_ref(handle.name())),
        );
        if user_paused {
            handle.start(None, true)?;
            Ok(())
        } else {
            self.unpause(handle).await
        }
    }

    pub async fn unpause(self: &Arc<Self>, handle: &ManagedTorrentHandle) -> anyhow::Result<()> {
        handle.shared.runtime.set_attention(None);
        let peer_rx = self.make_peer_rx_managed_torrent(handle, true);
        handle.start(peer_rx, false)?;
        self.try_update_persistence_metadata(handle).await;
        Ok(())
    }

    pub async fn update_only_files(
        self: &Arc<Self>,
        handle: &ManagedTorrentHandle,
        only_files: &HashSet<usize>,
    ) -> anyhow::Result<()> {
        handle.update_only_files(only_files)?;
        self.try_update_persistence_metadata(handle).await;
        Ok(())
    }

    pub fn listen_addr(&self) -> Option<SocketAddr> {
        self.listen_addr
    }

    pub fn announce_port(&self) -> Option<u16> {
        self.announce_port
    }

    async fn resolve_magnet(
        self: &Arc<Self>,
        info_hash: Id20,
        peer_rx: PeerStream,
        trackers: &[url::Url],
        peer_opts: Option<PeerConnectionOptions>,
    ) -> anyhow::Result<ResolveMagnetResult> {
        match read_metainfo_from_peer_receiver(
            self.peer_id,
            info_hash,
            Default::default(),
            peer_rx,
            Some(self.merge_peer_opts(peer_opts)),
            self.connector.clone(),
            self.client_name_and_version.clone(),
        )
        .await
        {
            ReadMetainfoResult::Found {
                info,
                info_bytes,
                rx,
                seen,
            } => {
                trace!(?info, "received result from DHT");
                let info = info.validate()?;
                Ok(ResolveMagnetResult {
                    metadata: TorrentMetadata::new(
                        info,
                        torrent_file_from_info_bytes(info_bytes.as_ref(), trackers)?,
                        info_bytes.0,
                    )?,
                    peer_rx: rx,
                    seen_peers: {
                        let seen = seen.into_iter().collect_vec();
                        for peer in &seen {
                            trace!(?peer, "seen")
                        }
                        seen
                    },
                })
            }
            ReadMetainfoResult::ChannelClosed { .. } => {
                Err(crate::pending_magnets::MetadataNotReady(
                    "ran out of peers to ask for the metadata (no peers yet)".into(),
                )
                .into())
            }
        }
    }

    pub async fn create_and_serve_torrent(
        self: &Arc<Self>,
        path: &Path,
        opts: CreateTorrentOptions<'_>,
    ) -> Result<(CreateTorrentResult, ManagedTorrentHandle), ApiError> {
        if !path.exists() {
            return Err(ApiError::from((
                StatusCode::BAD_REQUEST,
                "path doesn't exist",
            )));
        }

        let torrent = create_torrent(path, opts, &self.spawner)
            .await
            .with_status(StatusCode::BAD_REQUEST)?;

        let bytes = torrent.as_bytes()?;

        let handle = self
            .add_torrent(
                AddTorrent::TorrentFileBytes(bytes.clone()),
                Some(AddTorrentOptions {
                    paused: false,
                    overwrite: true,
                    output_folder: Some(
                        torrent
                            .output_folder
                            .to_str()
                            .context("invalid utf-8")?
                            .to_owned(),
                    ),
                    ..Default::default()
                }),
            )
            .await?
            .into_handle()
            .context("error adding to session")?;

        Ok((torrent, handle))
    }
}

pub(crate) struct ResolveMagnetResult {
    pub metadata: TorrentMetadata,
    pub peer_rx: PeerStream,
    pub seen_peers: Vec<SocketAddr>,
}

fn remove_files_and_dirs(
    infos: &FileInfos,
    files: &dyn TorrentStorage,
    renames: &std::collections::HashMap<usize, PathBuf>,
) {
    let mut all_dirs: HashSet<PathBuf> = HashSet::new();
    for (id, fi) in infos.iter().enumerate() {
        if fi.attrs.padding {
            continue;
        }
        let path = renames
            .get(&id)
            .cloned()
            .unwrap_or_else(|| fi.relative_filename.clone());
        if let Err(e) = files.remove_file(id, &path) {
            warn!(?path, error=?e, "could not delete file");
        } else {
            debug!(?path, "deleted the file")
        }
        let mut fname = path.as_path();
        while let Some(parent) = fname.parent() {
            if parent != Path::new("") {
                all_dirs.insert(parent.to_path_buf());
            }
            fname = parent;
        }
    }

    let all_dirs = {
        let mut v = all_dirs.into_iter().collect::<Vec<_>>();
        v.sort_unstable_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
        v
    };
    for dir in all_dirs {
        if let Err(e) = files.remove_directory_if_empty(&dir) {
            warn!("error removing {dir:?}: {e:#}");
        } else {
            debug!("removed {dir:?}")
        }
    }
}

// Ad adapter for converting stats into the format that tracker_comms accepts.
struct PeerRxTorrentInfo {
    info_hash: Id20,
    session: Arc<Session>,
}

impl tracker_comms::TorrentStatsProvider for PeerRxTorrentInfo {
    fn get(&self) -> tracker_comms::TrackerCommsStats {
        let mt = self.session.with_torrents(|torrents| {
            for (_, mt) in torrents {
                if mt.info_hash() == self.info_hash {
                    return Some(mt.clone());
                }
            }
            None
        });
        let mt = match mt {
            Some(mt) => mt,
            None => {
                trace!(info_hash=?self.info_hash, "can't find torrent in the session, using default stats");
                return Default::default();
            }
        };
        let stats = mt.stats();

        use crate::torrent_state::stats::TorrentStatsState as TS;
        use tracker_comms::TrackerCommsStatsState as S;

        tracker_comms::TrackerCommsStats {
            downloaded_bytes: stats.progress_bytes,
            total_bytes: stats.total_bytes,
            uploaded_bytes: stats.uploaded_bytes,
            torrent_state: match stats.state {
                TS::Initializing { .. } => S::Initializing,
                TS::Live => S::Live,
                TS::Paused => S::Paused,
                TS::Error => S::None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use buffers::ByteBuf;
    use itertools::Itertools;
    use librqbit_core::torrent_metainfo::{TorrentMetaV1, torrent_from_bytes};

    use super::{is_bare_info_hash, torrent_file_from_info_bytes};

    #[test]
    fn test_is_bare_info_hash() {
        assert!(is_bare_info_hash(
            "08ada5a7a6183aae1e09d831df6748d566095a10"
        ));
        assert!(is_bare_info_hash(
            "08ADA5A7A6183AAE1E09D831DF6748D566095A10"
        ));
        // 40 characters, but a URL.
        assert!(!is_bare_info_hash(
            "https://nyaa.si/download/2164312.torrent"
        ));
        assert!(!is_bare_info_hash(
            "08ada5a7a6183aae1e09d831df6748d566095a1"
        ));
    }

    #[test]
    fn test_torrent_file_from_info_and_bytes() {
        fn get_trackers(info: &TorrentMetaV1<ByteBuf>) -> Vec<url::Url> {
            info.iter_announce()
                .filter_map(|t| std::str::from_utf8(t.as_ref()).ok().map(|t| t.to_owned()))
                .filter_map(|t| t.parse().ok())
                .collect_vec()
        }

        let orig_full_torrent =
            include_bytes!("../resources/ubuntu-21.04-desktop-amd64.iso.torrent");
        let parsed = torrent_from_bytes(&orig_full_torrent[..]).unwrap();
        let parsed_trackers = get_trackers(&parsed);

        let generated_torrent =
            torrent_file_from_info_bytes(parsed.info.raw_bytes.as_ref(), &parsed_trackers).unwrap();
        let generated_parsed = torrent_from_bytes(generated_torrent.as_ref()).unwrap();
        assert_eq!(parsed.info_hash, generated_parsed.info_hash);
        assert_eq!(parsed.info, generated_parsed.info);
        assert_eq!(parsed_trackers, get_trackers(&generated_parsed));
    }
}


fn drop_incomplete_extension(
    handle: &ManagedTorrentHandle,
    incomplete_ext: &str,
) -> anyhow::Result<()> {
    let metadata = handle
        .with_metadata(|m| {
            m.file_infos
                .iter()
                .enumerate()
                .map(|(i, fi)| {
                    (
                        i,
                        fi.relative_filename.clone(),
                        fi.attrs.padding,
                    )
                })
                .collect::<Vec<_>>()
        })
        .context("torrent metadata not resolved")?;

    let only = handle.only_files();
    for (file_id, original, padding) in metadata {
        if padding {
            continue;
        }
        // Deselected files aren't complete: they keep the extension.
        if only.as_ref().is_some_and(|o| !o.contains(&file_id)) {
            continue;
        }
        let current = handle
            .shared()
            .file_rename(file_id)
            .unwrap_or_else(|| original.clone());
        let s = current.to_string_lossy();
        if !s.ends_with(incomplete_ext) {
            continue;
        }
        let trimmed = &s[..s.len() - incomplete_ext.len()];
        if trimmed.is_empty() {
            warn!(file_id, "refusing to drop incomplete ext: empty result");
            continue;
        }
        let new_path = PathBuf::from(trimmed);
        if new_path == current {
            continue;
        }
        let target = handle.output_folder().join(&new_path);
        if target.symlink_metadata().is_ok() {
            warn!(file_id, ?target, "not dropping the incomplete extension: a file with the final name exists (not overwriting)");
            continue;
        }
        handle
            .rename_file(file_id, new_path)
            .with_context(|| format!("rename file_id={file_id}"))?;
    }
    Ok(())
}

/// The folder auto-organize puts this torrent in: `<root>/<type folder>`.
fn organize_base(
    handle: &ManagedTorrentHandle,
    prefs: &SessionPreferences,
    default_root: PathBuf,
) -> PathBuf {
    let info_hash = handle.info_hash().as_string();
    let name = handle.name().unwrap_or_else(|| info_hash.clone());
    let file_paths: Vec<String> = handle
        .with_metadata(|m| {
            m.file_infos
                .iter()
                .filter(|fi| !fi.attrs.padding)
                .map(|fi| fi.relative_filename.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    // Torznab number given at add (or edited), else from the (source, id) table,
    // else name heuristics.
    let category = handle.category();
    let (media, from_torznab) = match category
        .effective_torznab()
        .and_then(crate::media_classify::media_type_from_torznab_category)
    {
        Some(m) => (m, true),
        None => (
            crate::media_classify::classify_media(&name, &file_paths),
            false,
        ),
    };
    let type_folder = prefs.folder_for_media(media).to_owned();
    let root = prefs
        .auto_organize_root
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or(default_root);

    let base = root.join(&type_folder);
    info!(
        id = handle.id(),
        media = media.as_str(),
        from_torznab,
        torznab_category = ?category.effective_torznab(),
        category = ?category.label(),
        type_folder = %type_folder,
        ?base,
        "auto-organize classification"
    );
    base
}

fn auto_organize_torrent(
    handle: &ManagedTorrentHandle,
    prefs: &SessionPreferences,
    default_root: PathBuf,
) -> anyhow::Result<crate::torrent_state::RelocateReport> {
    // `<root>/<type>/<TorrentName>` (a single file goes straight into `<root>/<type>`).
    let dest = match handle.shared.move_dest.read().clone() {
        Some(d) => d,
        None => handle.into_destination(&organize_base(handle, prefs, default_root))?,
    };
    handle.relocate_output(dest, false)
}

/// Where completed torrents go (first relocating completion action), for "Move files
/// individually as they complete". `None`: no move configured, or the first one copies.
fn completion_move_base(
    prefs: &SessionPreferences,
    handle: &ManagedTorrentHandle,
    default_root: PathBuf,
) -> Option<PathBuf> {
    for a in prefs.effective_actions() {
        match a {
            CompletionAction::Move { path, copy } if !path.trim().is_empty() => {
                return (!copy).then(|| PathBuf::from(path));
            }
            CompletionAction::Organize => {
                return Some(organize_base(handle, prefs, default_root));
            }
            _ => {}
        }
    }
    None
}

/// `dest`, or a free `dest (2)` when one of the torrent's files (final names) is already
/// there as somebody else's file.
fn pick_torrent_dest(handle: &ManagedTorrentHandle, dest: PathBuf, ext: Option<&str>) -> PathBuf {
    if !dest.exists() || handle.layout().map(|l| l.single_file).unwrap_or(true) {
        return dest;
    }
    let rels: Vec<PathBuf> = handle
        .with_metadata(|m| {
            m.file_infos
                .iter()
                .enumerate()
                .filter(|(_, fi)| !fi.attrs.padding)
                .map(|(i, fi)| {
                    let r = handle.shared.file_rename(i).unwrap_or_else(|| fi.relative_filename.clone());
                    match ext.and_then(|e| r.to_str().and_then(|s| s.strip_suffix(e))) {
                        Some(t) if !t.is_empty() && !r.is_absolute() => PathBuf::from(t),
                        _ => r,
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    if rels.iter().any(|r| !r.is_absolute() && dest.join(r).symlink_metadata().is_ok()) {
        crate::relocate::free_path(&dest, false)
    } else {
        dest
    }
}

/// Move `DropIncompleteExt` in front of the first move / organize action.
fn drop_ext_before_moves(mut actions: Vec<CompletionAction>) -> Vec<CompletionAction> {
    let Some(drop_at) = actions
        .iter()
        .position(|a| matches!(a, CompletionAction::DropIncompleteExt))
    else {
        return actions;
    };
    let first_move = actions
        .iter()
        .position(|a| matches!(a, CompletionAction::Move { .. } | CompletionAction::Organize));
    if let Some(m) = first_move
        && m < drop_at
    {
        let a = actions.remove(drop_at);
        actions.insert(m, a);
    }
    actions
}

#[cfg(test)]
mod move_order_tests {
    use super::*;

    #[test]
    fn incomplete_extension_comes_off_before_the_first_move() {
        let mv = || CompletionAction::Move { path: "/done".into(), copy: false };
        let sh = || CompletionAction::Shell { command: "true".into() };
        let got = drop_ext_before_moves(vec![sh(), mv(), CompletionAction::Organize, CompletionAction::DropIncompleteExt]);
        assert_eq!(got, vec![sh(), CompletionAction::DropIncompleteExt, mv(), CompletionAction::Organize]);
        // Already in front, or no move at all: unchanged.
        let a = vec![CompletionAction::DropIncompleteExt, mv()];
        assert_eq!(drop_ext_before_moves(a.clone()), a);
        let a = vec![sh(), CompletionAction::DropIncompleteExt];
        assert_eq!(drop_ext_before_moves(a.clone()), a);
    }
}

// ---------------------------------------------------------------------------------------
// Queueing (active torrent limits)
// ---------------------------------------------------------------------------------------

impl Session {
    /// Whether a torrent that wants to run must be held by the queue right now.
    pub(crate) fn queue_should_hold(&self, id: TorrentId) -> bool {
        self.preferences.queue_limits().is_some() && !self.queue.is_admitted(id)
    }

    /// Move torrents in the queue (multi-select; relative order kept). Persisted.
    pub fn queue_move(
        &self,
        ids: &[TorrentIdOrHash],
        mv: crate::torrent_queue::QueueMove,
    ) -> anyhow::Result<()> {
        self.queue_sync();
        let mut sel = HashSet::new();
        for id in ids {
            let h = self
                .get(*id)
                .with_context(|| format!("torrent {id} not found"))?;
            sel.insert(h.info_hash());
        }
        self.queue.move_hashes(&sel, mv);
        Ok(())
    }

    /// Queue order as torrent ids.
    pub fn queue_order(&self) -> Vec<TorrentId> {
        self.queue_sync();
        let db = self.db.read();
        let by_hash: HashMap<Id20, TorrentId> =
            db.torrents.values().map(|t| (t.info_hash(), t.id())).collect();
        self.queue
            .order()
            .iter()
            .filter_map(|h| by_hash.get(h).copied())
            .collect()
    }

    fn queue_sync(&self) {
        let present: Vec<(TorrentId, Id20)> = self
            .db
            .read()
            .torrents
            .values()
            .map(|t| (t.id(), t.info_hash()))
            .collect();
        self.queue.sync(&present);
    }

    fn start_queue_manager(self: &Arc<Self>) {
        self.spawn(
            debug_span!(parent: self.rs(), "queue_manager"),
            "queue_manager",
            {
                let s = Arc::downgrade(self);
                async move {
                    loop {
                        let kick = {
                            let Some(s) = s.upgrade() else {
                                return Ok(());
                            };
                            s.queue_tick();
                            let q = s.queue.clone();
                            drop(s);
                            q
                        };
                        tokio::select! {
                            _ = kick.kick.notified() => {
                                // Let bursts of state changes settle.
                                tokio::time::sleep(Duration::from_millis(300)).await;
                            }
                            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                        }
                    }
                }
            },
        )
    }

    /// One pass of the queue manager: compute which torrents may run (in queue order) and
    /// hold / start torrents accordingly.
    fn queue_tick(self: &Arc<Self>) {
        use crate::torrent_queue::{QueueCandidate, admit, admit_with};
        self.queue_sync();
        let torrents: Vec<ManagedTorrentHandle> =
            self.db.read().torrents.values().cloned().collect();
        let Some(limits) = self.preferences.queue_limits() else {
            // Queueing off: release anything still held.
            for t in torrents.iter().filter(|t| t.shared.runtime.queue_held()) {
                self.queue.admit_one(t.id());
                info!(id = t.id(), "queueing disabled: starting held torrent");
                self.queue_start(t);
            }
            return;
        };
        let pos: HashMap<Id20, usize> = self
            .queue
            .order()
            .into_iter()
            .enumerate()
            .map(|(i, h)| (h, i))
            .collect();
        let now = std::time::Instant::now();
        let mut up_bps: HashMap<TorrentId, u64> = HashMap::new();
        let mut cands: Vec<(usize, QueueCandidate)> = Vec::new();
        for t in &torrents {
            let held = t.shared.runtime.queue_held();
            let (active, finished, down, up) = {
                let g = t.locked.read();
                match &g.state {
                    ManagedTorrentState::Live(l) => {
                        let hns = l.get_hns().unwrap_or_default();
                        (
                            true,
                            hns.finished(),
                            l.down_speed_estimator().mbps(),
                            l.up_speed_estimator().mbps(),
                        )
                    }
                    ManagedTorrentState::Paused(p) if held => (false, p.hns().finished(), 0., 0.),
                    _ => {
                        self.queue.forget_speed(t.id());
                        continue;
                    }
                }
            };
            let to_bps = |mbps: f64| (mbps * 1024.0 * 1024.0) as u64;
            let slow = active && self.queue.observe_speed(t.id(), to_bps(down), to_bps(up), now);
            if !active {
                self.queue.forget_speed(t.id());
            }
            up_bps.insert(t.id(), to_bps(up));
            cands.push((
                pos.get(&t.info_hash()).copied().unwrap_or(usize::MAX),
                QueueCandidate {
                    id: t.id(),
                    seeding: finished,
                    active,
                    slow,
                },
            ));
        }
        cands.sort_by_key(|(p, c)| (*p, c.id));
        let cands: Vec<QueueCandidate> = cands.into_iter().map(|(_, c)| c).collect();
        let rotation = self
            .preferences
            .get()
            .queue_seed_rotation_secs
            .zip(limits.max_uploads);
        let admitted = if let Some((slot_secs, slots)) = rotation {
            use crate::torrent_queue::{SeedCand, rotate_seeds};
            let seeds: Vec<SeedCand> = cands
                .iter()
                .filter(|c| c.seeding)
                .map(|c| SeedCand {
                    id: c.id,
                    active: c.active,
                    uploading: up_bps.get(&c.id).copied().unwrap_or(0) >= 1024,
                })
                .collect();
            let slot_len = Duration::from_secs(slot_secs.max(1));
            let grace = (slot_len / 3).clamp(Duration::from_secs(20), Duration::from_secs(180));
            let res = {
                let mut st = self.queue.rotation.lock();
                rotate_seeds(&seeds, slots as usize, slot_len, grace, &mut st, now)
            };
            self.queue.set_seed_eta(res.eta_secs.clone());
            self.log_rotation(&res, now);
            admit_with(&cands, &limits, Some(&res.pick))
        } else {
            self.queue.set_seed_eta(HashMap::new());
            admit(&cands, &limits)
        };
        self.queue.set_admitted(admitted.clone());
        let by_id: HashMap<TorrentId, &ManagedTorrentHandle> =
            torrents.iter().map(|t| (t.id(), t)).collect();
        for c in &cands {
            let Some(t) = by_id.get(&c.id) else { continue };
            if c.active && !admitted.contains(&c.id) {
                info!(id = c.id, seeding = c.seeding, "queue: over active limits, holding torrent");
                t.shared.runtime.set_queue_held(true);
                if let Err(e) = t.pause() {
                    t.shared.runtime.set_queue_held(false);
                    warn!(id = c.id, "queue: error holding torrent: {e:#}");
                }
            } else if !c.active && admitted.contains(&c.id) {
                info!(id = c.id, seeding = c.seeding, "queue: slot free, starting torrent");
                self.queue_start(t);
            }
        }
    }

    /// Seeding-slot rotations are aggregated: one event at most every 10 minutes.
    fn log_rotation(&self, res: &crate::torrent_queue::RotationResult, now: std::time::Instant) {
        let mut g = self.queue.rotation_log.lock();
        g.0 += res.rotated_in.len() as u64;
        g.1 += res.rotated_out.len() as u64;
        if !res.rotated_in.is_empty() || !res.rotated_out.is_empty() {
            debug!(r#in = ?res.rotated_in, out = ?res.rotated_out, "queue: seeding slot rotation");
        }
        let due = g.2.map(|t| now.duration_since(t) >= Duration::from_secs(600)).unwrap_or(true);
        if due && (g.0 > 0 || g.1 > 0) {
            let msg = format!(
                "Seeding rotation: {} torrent(s) got a seeding slot, {} gave theirs up (since last report)",
                g.0, g.1
            );
            self.events.emit(crate::event_log::NewEvent::new(
                crate::event_log::kind::QUEUE_ROTATION,
                crate::event_log::Severity::Info,
                msg,
            ));
            *g = (0, 0, Some(now));
        }
    }

    fn queue_start(self: &Arc<Self>, t: &ManagedTorrentHandle) {
        let peer_rx = self.make_peer_rx_managed_torrent(t, true);
        if let Err(e) = t.start(peer_rx, false) {
            warn!(id = t.id(), "queue: error starting torrent: {e:#}");
        }
    }
}

const RULES_TICK_SECS: u64 = 5;

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn completion_action_label(a: &CompletionAction) -> String {
    match a {
        CompletionAction::Shell { command } => format!("shell: {command}"),
        CompletionAction::Move { path, copy } => {
            format!("{} to {path}", if *copy { "copy" } else { "move" })
        }
        CompletionAction::Organize => "organize".into(),
        CompletionAction::DropIncompleteExt => "drop incomplete extension".into(),
    }
}

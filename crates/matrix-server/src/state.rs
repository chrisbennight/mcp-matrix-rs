//! Shared engine state and the playback supervisor.
//!
//! `2026-07-28` is stateless: the transport builds a fresh handler per request, so
//! nothing that must outlive a request can live in the handler. Everything durable is
//! held here behind an [`Arc`] the handler factory clones, and every handle a caller
//! receives is a key into this state rather than a session.

use matrix_device::{DdpSender, WledClient};
use matrix_frame::{Canvas, FrameSequence, Rate};
use matrix_playout::{FpsFeedback, Playout, PowerBudget};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("no asset with handle {0}")]
    UnknownAsset(String),

    #[error("nothing is playing")]
    NothingPlaying,

    #[error("playback {requested} is over; {playing} is playing")]
    OtherPlaying { requested: String, playing: String },

    #[error("the panel is unreachable: {0}")]
    Device(String),

    #[error("playback failed: {0}")]
    Playback(String),
}

impl EngineError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownAsset(_) => "matrix_unknown_asset",
            Self::NothingPlaying | Self::OtherPlaying { .. } => "matrix_nothing_playing",
            Self::Device(_) => "matrix_device_unreachable",
            Self::Playback(_) => "matrix_playback_failed",
        }
    }
}

/// A normalized asset held in memory, addressed by an opaque handle.
#[derive(Debug, Clone)]
pub struct Asset {
    pub handle: String,
    pub sequence: FrameSequence,
    pub source_bytes: u64,
    pub media_type: String,
}

impl Asset {
    /// Memory the store charges for the asset. The media type comes from the caller.
    fn held_bytes(&self) -> u64 {
        (self.sequence.len() * self.sequence.canvas().byte_len() + self.media_type.len()) as u64
    }
}

/// The describable part of an asset, without its frames.
///
/// Listing and status are read paths; cloning a `FrameSequence` to answer them would
/// transiently duplicate every resident frame buffer — a full store is on the order of
/// the whole aggregate memory budget — to report a handful of numbers.
#[derive(Debug, Clone)]
pub struct AssetMeta {
    pub handle: String,
    pub frames: usize,
    pub fps: u16,
    pub duration: Duration,
    pub source_bytes: u64,
    pub media_type: String,
}

impl AssetMeta {
    fn of(asset: &Asset) -> Self {
        Self {
            handle: asset.handle.clone(),
            frames: asset.sequence.len(),
            fps: asset.sequence.rate().fps(),
            duration: asset.sequence.duration(),
            source_bytes: asset.source_bytes,
            media_type: asset.media_type.clone(),
        }
    }
}

/// What is currently on the panel.
#[derive(Debug)]
struct Playback {
    handle: String,
    asset: String,
    task: JoinHandle<()>,
    cancel: tokio_util::sync::CancellationToken,
}

/// Resident assets and their insertion order, so eviction is oldest-first.
#[derive(Debug, Default)]
struct AssetStore {
    by_handle: HashMap<String, Asset>,
    order: std::collections::VecDeque<String>,
    /// Frame bytes resident across every asset.
    bytes: u64,
}

impl AssetStore {
    fn remove(&mut self, handle: &str) -> bool {
        let Some(asset) = self.by_handle.remove(handle) else {
            return false;
        };
        self.bytes -= asset.held_bytes();
        self.order.retain(|h| h != handle);
        true
    }
}

pub(crate) const MIB: u64 = 1024 * 1024;

/// What the HTTP library (hyper) allocates to read from each open connection.
const CONNECTION_BUFFER_BYTES: u64 = 8 * 1024;

/// Default memory for resident normalized assets: eight of the largest one the default
/// decode memory admits.
pub const DEFAULT_ASSET_MEMORY_BYTES: u64 = 192 * 1024 * 1024;

/// Everything that survives a request.
#[derive(Debug)]
pub struct Engine {
    pub canvas: Canvas,
    pub target_rate: Rate,
    /// Bounds every decode this engine runs. Held here rather than taken from
    /// `Limits::default()` at each call site so an operator's tuning reaches the
    /// decoder; the address-space ceiling has to track the host FFmpeg runs on.
    pub media_limits: matrix_media::Limits,
    /// Memory for resident assets; the oldest make room for a new one.
    pub(crate) asset_memory_bytes: u64,
    wled: WledClient,
    ddp_target: SocketAddr,
    feedback: FpsFeedback,
    assets: Mutex<AssetStore>,
    playback: Mutex<Option<Playback>>,
    counter: AtomicU64,
    /// Distinguishes this process's handles from a predecessor's.
    ///
    /// A counter alone restarts at 1, so a well-formed handle held across a restart
    /// would silently alias a different asset or playback. With a per-process token in
    /// every handle, a stale handle fails the lookup and the caller gets the unknown-
    /// handle error instead of someone else's asset.
    instance: String,
    /// Aggregate bound on concurrent decodes.
    ///
    /// Each decode is individually bounded — deadline, address space, output ceiling —
    /// but nothing in the engine crates limits how many run at once, and each one is a
    /// subprocess competing with the playout pump for CPU. One decode per CPU this
    /// process may use; further submissions wait.
    decodes: tokio::sync::Semaphore,
    /// The asset memory setting again, in KiB, for the bodies of running requests.
    requests: tokio::sync::Semaphore,
}

/// A random-enough per-process token without a dependency: `RandomState` is seeded from
/// the platform CSPRNG per instance, and hashing nothing distills that seed to a u64.
/// This is an identifier namespace, not a security boundary — handles are not secrets.
fn instance_token() -> String {
    use std::hash::{BuildHasher, Hasher, RandomState};
    let token = RandomState::new().build_hasher().finish();
    format!("{:08x}", token as u32)
}

impl Engine {
    pub fn new(
        canvas: Canvas,
        target_rate: Rate,
        wled: WledClient,
        ddp_target: SocketAddr,
    ) -> Arc<Self> {
        Self::with_limits(
            canvas,
            target_rate,
            wled,
            ddp_target,
            matrix_media::Limits::default(),
            DEFAULT_ASSET_MEMORY_BYTES,
        )
    }

    pub fn with_limits(
        canvas: Canvas,
        target_rate: Rate,
        wled: WledClient,
        ddp_target: SocketAddr,
        media_limits: matrix_media::Limits,
        asset_memory_bytes: u64,
    ) -> Arc<Self> {
        Arc::new(Self {
            canvas,
            target_rate,
            media_limits,
            asset_memory_bytes,
            wled,
            ddp_target,
            feedback: FpsFeedback::new(),
            assets: Mutex::new(AssetStore::default()),
            playback: Mutex::new(None),
            counter: AtomicU64::new(1),
            instance: instance_token(),
            decodes: tokio::sync::Semaphore::new(
                std::thread::available_parallelism().map_or(1, usize::from),
            ),
            requests: tokio::sync::Semaphore::new(asset_memory_bytes.div_ceil(1024) as usize),
        })
    }

    pub fn wled(&self) -> &WledClient {
        &self.wled
    }

    pub fn feedback(&self) -> &FpsFeedback {
        &self.feedback
    }

    /// Hold a decode slot for the duration of one ingest, waiting for one if needed.
    pub async fn acquire_decode_slot(&self) -> tokio::sync::SemaphorePermit<'_> {
        self.decodes
            .acquire()
            .await
            .expect("the decode semaphore is never closed")
    }

    /// Hold memory for a request body, waiting until it is free. `None` when the body
    /// alone is larger than the setting. A body that fits the read buffer its connection
    /// holds anyway never waits: that covers calls such as status and stop.
    pub async fn reserve_request(&self, bytes: u64) -> Option<tokio::sync::SemaphorePermit<'_>> {
        if bytes > self.asset_memory_bytes {
            return None;
        }
        let kib = if bytes <= CONNECTION_BUFFER_BYTES {
            0
        } else {
            bytes.div_ceil(1024)
        };
        self.requests
            .acquire_many(u32::try_from(kib).ok()?)
            .await
            .ok()
    }

    fn mint(&self, prefix: &str) -> String {
        format!(
            "{prefix}_{}_{}",
            self.instance,
            self.counter.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// A fresh asset handle, for a caller assembling an [`Asset`] it will store
    /// through [`Engine::store_prepared_asset`] once its side effects have succeeded.
    pub fn mint_asset_handle(&self) -> String {
        self.mint("asset")
    }

    pub async fn store_asset(
        &self,
        sequence: FrameSequence,
        source_bytes: u64,
        media_type: String,
    ) -> Asset {
        let asset = Asset {
            handle: self.mint("asset"),
            sequence,
            source_bytes,
            media_type,
        };
        self.store_prepared_asset(asset.clone()).await;
        asset
    }

    /// Commit an already-assembled asset under the same memory budget.
    pub async fn store_prepared_asset(&self, asset: Asset) {
        let mut store = self.assets.lock().await;
        // Oldest-first eviction when memory runs out. Playback owns a clone of its
        // sequence, so evicting the asset that happens to be playing cannot rip frames
        // from the pump — its handle simply stops resolving.
        let bytes = asset.held_bytes();
        while store.bytes + bytes > self.asset_memory_bytes
            && let Some(oldest) = store.order.front().cloned()
        {
            store.remove(&oldest);
        }
        store.bytes += bytes;
        store.order.push_back(asset.handle.clone());
        store.by_handle.insert(asset.handle.clone(), asset);
    }

    pub async fn asset(&self, handle: &str) -> Option<Asset> {
        self.assets.lock().await.by_handle.get(handle).cloned()
    }

    /// Remove one asset. True when it was resident.
    pub async fn remove_asset(&self, handle: &str) -> bool {
        self.assets.lock().await.remove(handle)
    }

    /// Metadata for every resident asset, oldest first. Never clones frame data.
    pub async fn asset_metas(&self) -> Vec<AssetMeta> {
        let store = self.assets.lock().await;
        store
            .order
            .iter()
            .filter_map(|handle| store.by_handle.get(handle).map(AssetMeta::of))
            .collect()
    }

    /// Resident asset count, for status. Never clones anything.
    pub async fn asset_count(&self) -> usize {
        self.assets.lock().await.order.len()
    }

    /// Poll the device once and publish what it reports.
    ///
    /// The published framerate is what paces the pump, so this is not diagnostic — a
    /// server that never polls leaves the pump running on stale feedback.
    pub async fn poll_device(&self) -> Result<matrix_device::DeviceInfo, EngineError> {
        let info = self
            .wled
            .info()
            .await
            .map_err(|e| EngineError::Device(format!("{}: {e}", e.code())))?;
        self.feedback.publish(info.leds.fps);
        Ok(info)
    }

    /// Start playing an asset, replacing whatever was playing.
    ///
    /// The returned handle names this playback; a later stop naming a stale handle is
    /// refused rather than cancelling whatever happens to be running now.
    pub async fn play(
        self: &Arc<Self>,
        asset_handle: &str,
        looping: bool,
    ) -> Result<String, EngineError> {
        let asset = self
            .asset(asset_handle)
            .await
            .ok_or_else(|| EngineError::UnknownAsset(asset_handle.to_string()))?;
        self.play_asset(&asset, looping).await
    }

    /// Start playing an asset the caller already holds.
    ///
    /// Exists so a path that mints its own asset can start playback before committing
    /// the asset to the store — a failed start then costs nothing and evicts nothing.
    pub async fn play_asset(
        self: &Arc<Self>,
        asset: &Asset,
        looping: bool,
    ) -> Result<String, EngineError> {
        let info = self.poll_device().await?;
        let budget = PowerBudget::from_device(info.leds.max_power_ma);

        let sender = DdpSender::connect(self.ddp_target)
            .await
            .map_err(|e| EngineError::Device(format!("{}: {e}", e.code())))?;

        let handle = self.mint("play");
        let cancel = tokio_util::sync::CancellationToken::new();
        let child = cancel.clone();
        let feedback = self.feedback.clone();
        let target_rate = self.target_rate;
        let sequence = asset.sequence.clone();
        let engine = Arc::clone(self);
        let task_handle = handle.clone();

        // Replacement, spawn, and installation happen under one lock acquisition.
        // Taking the old record and installing the new one separately lets two
        // concurrent plays each pass the stop, then overwrite each other's record —
        // the overwritten task keeps streaming with nothing pointing at it and no stop
        // can ever reach it. Spawning inside the lock also means the task's own
        // completion cleanup below cannot observe the record before it is installed.
        let mut guard = self.playback.lock().await;
        if let Some(previous) = guard.take() {
            previous.cancel.cancel();
            previous.task.abort();
        }

        let task = tokio::spawn(async move {
            let mut playout = Playout::new(sender, target_rate, budget);
            tokio::select! {
                _ = child.cancelled() => return,
                result = playout.run(&sequence, looping, &feedback, None) => {
                    if let Err(e) = result {
                        tracing::warn!(error = %e, "playback ended on a sink failure");
                    }
                }
            }
            // A run that finished or failed must stop advertising itself as playing;
            // only explicit stop and replacement remove the record otherwise. Guarded
            // by handle so a replacement installed while this ran is left alone.
            let mut guard = engine.playback.lock().await;
            if guard.as_ref().is_some_and(|p| p.handle == task_handle) {
                *guard = None;
            }
        });

        *guard = Some(Playback {
            handle: handle.clone(),
            asset: asset.handle.clone(),
            task,
            cancel,
        });
        Ok(handle)
    }

    pub async fn stop(&self, playback_handle: Option<&str>) -> Result<String, EngineError> {
        let mut guard = self.playback.lock().await;
        let current = guard.as_ref().ok_or(EngineError::NothingPlaying)?;

        if let Some(requested) = playback_handle
            && requested != current.handle
        {
            return Err(EngineError::OtherPlaying {
                requested: requested.into(),
                playing: current.handle.clone(),
            });
        }

        let stopped = current.handle.clone();
        if let Some(previous) = guard.take() {
            previous.cancel.cancel();
            previous.task.abort();
        }
        Ok(stopped)
    }

    /// Handle and asset of what is playing, if anything.
    pub async fn playing(&self) -> Option<(String, String)> {
        self.playback
            .lock()
            .await
            .as_ref()
            .map(|p| (p.handle.clone(), p.asset.clone()))
    }

    pub async fn set_brightness(&self, level: u8) -> Result<(), EngineError> {
        self.wled
            .set_brightness(level)
            .await
            .map_err(|e| EngineError::Device(format!("{}: {e}", e.code())))
    }

    pub async fn set_power(&self, on: bool) -> Result<(), EngineError> {
        self.wled
            .set_power(on)
            .await
            .map_err(|e| EngineError::Device(format!("{}: {e}", e.code())))
    }
}

/// How often the device is polled while something is playing.
pub const DEVICE_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Poll the device forever, publishing its framerate.
///
/// Spawned once at startup. Without it `FpsFeedback` never changes and the pump's rate
/// adaptation has nothing to adapt to.
pub async fn run_device_poller(engine: Arc<Engine>) {
    let mut ticker = tokio::time::interval(DEVICE_POLL_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        if let Err(e) = engine.poll_device().await {
            tracing::debug!(error = %e, "device poll failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_frame::{Frame, Rgb};

    fn canvas() -> Canvas {
        Canvas::new(8, 8).expect("valid")
    }

    fn sequence(len: usize) -> FrameSequence {
        let frames = (0..len)
            .map(|i| {
                let mut f = Frame::blank(canvas());
                f.fill(Rgb::new(u8::try_from(i).unwrap_or(0), 0, 0));
                f
            })
            .collect();
        FrameSequence::new(Rate::new(25).expect("valid"), frames).expect("uniform")
    }

    fn engine() -> Arc<Engine> {
        Engine::new(
            canvas(),
            Rate::new(25).expect("valid"),
            WledClient::new("http://127.0.0.1:1", Duration::from_millis(50)).expect("valid"),
            "127.0.0.1:4048".parse().expect("valid"),
        )
    }

    #[tokio::test]
    async fn a_stored_asset_is_retrievable_by_its_handle() {
        let engine = engine();
        let asset = engine
            .store_asset(sequence(3), 1024, "image/gif".into())
            .await;

        let found = engine.asset(&asset.handle).await.expect("stored");
        assert_eq!(found.handle, asset.handle);
        assert_eq!(found.sequence.len(), 3);
        assert_eq!(found.media_type, "image/gif");
    }

    #[tokio::test]
    async fn handles_are_unique_across_assets() {
        let engine = engine();
        let a = engine.store_asset(sequence(1), 1, "a".into()).await;
        let b = engine.store_asset(sequence(1), 1, "b".into()).await;
        assert_ne!(a.handle, b.handle);
    }

    #[tokio::test]
    async fn an_unknown_asset_handle_is_refused_with_a_stable_code() {
        let err = engine()
            .play("asset_nope", false)
            .await
            .expect_err("no such asset");
        assert_eq!(err.code(), "matrix_unknown_asset");
    }

    #[tokio::test]
    async fn playing_an_asset_requires_a_reachable_device() {
        // Nothing listens on the configured port, so the device poll must fail rather
        // than starting playback against a panel that is not there.
        let engine = engine();
        let asset = engine.store_asset(sequence(2), 1, "x".into()).await;
        let err = engine
            .play(&asset.handle, false)
            .await
            .expect_err("device unreachable");
        assert_eq!(err.code(), "matrix_device_unreachable");
        assert!(engine.playing().await.is_none());
    }

    #[tokio::test]
    async fn stopping_when_nothing_plays_is_refused() {
        let err = engine().stop(None).await.expect_err("nothing playing");
        assert_eq!(err.code(), "matrix_nothing_playing");
    }

    #[tokio::test]
    async fn the_asset_store_evicts_oldest_first_when_its_memory_is_used_up() {
        let engine = Engine::with_limits(
            canvas(),
            Rate::new(25).expect("valid"),
            WledClient::new("http://127.0.0.1:1", Duration::from_millis(50)).expect("valid"),
            "127.0.0.1:4048".parse().expect("valid"),
            matrix_media::Limits::default(),
            // Ten frames, and the one-byte media types of the assets.
            canvas().byte_len() as u64 * 10 + 10,
        );
        let oldest = engine.store_asset(sequence(4), 1, "x".into()).await.handle;
        for _ in 0..6 {
            engine.store_asset(sequence(1), 1, "x".into()).await;
        }
        assert_eq!(engine.asset_count().await, 7, "ten frames fit");

        let newest = engine.store_asset(sequence(1), 1, "x".into()).await.handle;
        assert!(engine.asset(&oldest).await.is_none());
        assert!(engine.asset(&newest).await.is_some());
        assert_eq!(engine.asset_count().await, 7, "only the oldest made room");
    }

    #[tokio::test]
    async fn request_bodies_wait_for_memory_and_only_an_oversized_one_is_refused() {
        let engine = engine();
        let all = engine.reserve_request(DEFAULT_ASSET_MEMORY_BYTES).await;
        assert!(all.is_some());
        // Inline media well under 1 MiB counts as well.
        let waiting = engine.reserve_request(CONNECTION_BUFFER_BYTES + 1);
        tokio::pin!(waiting);
        let early = tokio::time::timeout(Duration::from_millis(20), &mut waiting).await;
        assert!(early.is_err(), "no memory is free yet");
        let small = tokio::time::timeout(Duration::from_millis(20), engine.reserve_request(500));
        assert!(small.await.is_ok(), "small calls do not wait");
        drop(all);
        assert!(waiting.await.is_some());
        let oversized = engine.reserve_request(DEFAULT_ASSET_MEMORY_BYTES + 1).await;
        assert!(oversized.is_none());
    }

    #[tokio::test]
    async fn assets_list_in_a_stable_order() {
        let engine = engine();
        for _ in 0..3 {
            engine.store_asset(sequence(1), 1, "x".into()).await;
        }
        let first = engine.asset_metas().await;
        let second = engine.asset_metas().await;
        assert_eq!(first.len(), 3);
        assert_eq!(engine.asset_count().await, 3);
        assert_eq!(
            first.iter().map(|a| &a.handle).collect::<Vec<_>>(),
            second.iter().map(|a| &a.handle).collect::<Vec<_>>()
        );
    }
}

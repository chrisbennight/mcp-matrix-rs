//! Binary entry point.
//!
//! Serves MCP `2026-07-28` over Streamable HTTP at `/mcp`, with `/healthz` for liveness,
//! or over stdio for a single spawning client when `--stdio` is set. Stateless: the HTTP
//! transport builds a handler per request, so the engine lives behind an `Arc` the
//! factory clones; the stdio session holds one handler for its lifetime.

use anyhow::{Context, Result};
use clap::Parser;
use matrix_frame::{Canvas, Rate};
use matrix_server::mcp::MediaBinaries;
use matrix_server::state::{Engine, ServerLimits, run_device_poller};
use std::net::SocketAddr;
use std::time::Duration;

const MIB: u64 = 1024 * 1024;

#[derive(Debug, Parser)]
#[command(
    name = "matrix-server",
    about = "MCP render server for a WLED LED matrix"
)]
struct Args {
    /// Address to listen on.
    #[arg(long, env = "MATRIX_HTTP_ADDR", default_value = "127.0.0.1:8080")]
    listen: SocketAddr,

    /// Origin of the WLED device, e.g. http://192.0.2.10
    #[arg(long, env = "MATRIX_WLED_URL")]
    wled_url: String,

    /// Address the panel receives DDP frames on.
    #[arg(long, env = "MATRIX_DDP_ADDR")]
    ddp_addr: SocketAddr,

    /// Panel width in pixels.
    #[arg(long, env = "MATRIX_WIDTH", default_value_t = 64)]
    width: u16,

    /// Panel height in pixels.
    #[arg(long, env = "MATRIX_HEIGHT", default_value_t = 64)]
    height: u16,

    /// Rate to aim for. The panel's reported framerate reduces this when it cannot keep
    /// up; nothing here raises it above what is asked for.
    #[arg(long, env = "MATRIX_TARGET_FPS", default_value_t = 25)]
    target_fps: u16,

    /// HTTP timeout for WLED JSON calls.
    #[arg(long, env = "MATRIX_DEVICE_TIMEOUT_MS", default_value_t = 3000)]
    device_timeout_ms: u64,

    /// Largest accepted media source, in MiB.
    #[arg(long, env = "MATRIX_MAX_SOURCE_MB", default_value_t = matrix_media::Limits::default().max_source_bytes / MIB)]
    max_source_mb: u64,

    /// Longest accepted media source, in seconds.
    #[arg(long, env = "MATRIX_MAX_DURATION_SECS", value_parser = clap::value_parser!(u64).range(1..), default_value_t = matrix_media::Limits::default().max_duration.as_secs())]
    max_duration_secs: u64,

    /// Largest accepted width or height of a media source, in pixels.
    #[arg(long, env = "MATRIX_MAX_SOURCE_DIMENSION", default_value_t = matrix_media::Limits::default().max_source_dimension)]
    max_source_dimension: u32,

    /// Most frames in one asset.
    #[arg(long, env = "MATRIX_MAX_FRAMES", value_parser = clap::value_parser!(u64).range(1..), default_value_t = matrix_media::Limits::default().max_frames)]
    max_frames: u64,

    /// Memory one decode may use for its frames, in MiB. An asset keeps at most half.
    #[arg(long, env = "MATRIX_MAX_DECODE_MEMORY_MB", default_value_t = matrix_media::Limits::default().max_normalized_bytes / MIB)]
    max_decode_memory_mb: u64,

    /// Time one decode may take, in seconds.
    #[arg(long, env = "MATRIX_DECODE_TIMEOUT_SECS", default_value_t = matrix_media::Limits::default().decode_timeout.as_secs())]
    decode_timeout_secs: u64,

    #[command(flatten)]
    limits: ServerLimits,

    /// Address-space ceiling, in MiB, imposed on each decoder subprocess. Enforced on
    /// Linux only; accepted but inert elsewhere, where the deadline and output ceilings
    /// still apply.
    ///
    /// The default is sized for an eight-core host. What FFmpeg reserves is mostly a
    /// startup cost that follows the host's visible CPU count rather than the media, so
    /// a wider machine may need this raised. The symptom is `media_decoder_failed` on
    /// media that should decode, scaled sources first.
    #[arg(
        long,
        env = "MATRIX_DECODER_ADDRESS_SPACE_MB",
        default_value_t = matrix_media::Limits::default().decoder_address_space_bytes / MIB
    )]
    decoder_address_space_mb: u64,

    #[arg(long, env = "MATRIX_FFMPEG_BIN", default_value = "ffmpeg")]
    ffmpeg_bin: String,

    #[arg(long, env = "MATRIX_FFPROBE_BIN", default_value = "ffprobe")]
    ffprobe_bin: String,

    /// Complete `Host`-header allowlist for the MCP transport's DNS-rebinding
    /// guard, comma-separated. Must include every authority clients or proxies dial.
    #[arg(
        long,
        env = "MATRIX_ALLOWED_HOSTS",
        value_delimiter = ',',
        default_value = "localhost,127.0.0.1,::1"
    )]
    allowed_hosts: Vec<String>,

    /// Public origin this server is reached at, which enables the transfer plane.
    ///
    /// Scheme and authority only, e.g. `https://panel.example.org`. Unset leaves the
    /// server inline-only. A trusted intermediary dials this to deliver media too large
    /// for a tool argument, and reuses the addresses it pinned for `/mcp` only when this
    /// names that same host — so it should be the origin `/mcp` is already served on.
    ///
    /// `http` is accepted for a deployment whose intermediary reaches this server over a
    /// private segment it already trusts in cleartext. Whether that holds is a property
    /// of the topology this process cannot see, so it is the operator's assertion to
    /// make; an intermediary refuses a plaintext descriptor from anywhere else.
    #[arg(long, env = "MATRIX_FILE_PUBLIC_URL")]
    file_public_url: Option<String>,

    /// Directory transfers are staged in. Created if absent; must be writable.
    #[arg(
        long,
        env = "MATRIX_FILE_STAGING_DIR",
        default_value = "/tmp/matrix-staging"
    )]
    file_staging_dir: std::path::PathBuf,

    /// How long an unused authorization or an unconsumed staged transfer survives.
    #[arg(long, env = "MATRIX_FILE_TTL_SECS", default_value_t = 300)]
    file_ttl_secs: u64,

    /// Ceiling on authorizations and staged transfers outstanding at once.
    #[arg(long, env = "MATRIX_FILE_MAX_STAGED", default_value_t = 4)]
    file_max_staged: usize,

    /// Probe a running instance on loopback and exit 0 or 1.
    #[arg(long)]
    healthcheck: bool,

    /// Serve MCP over stdio for the single client that spawned this process instead of
    /// listening on HTTP. `--listen` and `--allowed-hosts` are ignored in this mode.
    /// Combining it with `--healthcheck` is rejected: there is no HTTP endpoint to
    /// probe, and silently probing one anyway would report the wrong process's health.
    #[arg(long, env = "MATRIX_STDIO", conflicts_with = "healthcheck")]
    stdio: bool,
}

/// The decode bounds from the operator's settings.
fn media_limits(args: &Args) -> Result<matrix_media::Limits> {
    let mib = |value: u64| {
        value
            .checked_mul(MIB)
            .with_context(|| format!("{value} MiB overflows"))
    };
    Ok(matrix_media::Limits {
        max_source_bytes: mib(args.max_source_mb)?,
        max_duration: Duration::from_secs(args.max_duration_secs),
        max_source_dimension: args.max_source_dimension,
        max_frames: args.max_frames,
        decode_timeout: Duration::from_secs(args.decode_timeout_secs),
        max_normalized_bytes: mib(args.max_decode_memory_mb)?,
        decoder_address_space_bytes: mib(args.decoder_address_space_mb)?,
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    use tracing_subscriber::EnvFilter;
    let (filter, invalid_filter) = match std::env::var(EnvFilter::DEFAULT_ENV) {
        Ok(value) => match EnvFilter::try_new(&value) {
            Ok(filter) => (filter, None),
            Err(error) => ("info".into(), Some(format!("{value:?}: {error}"))),
        },
        Err(std::env::VarError::NotPresent) => ("info".into(), None),
        Err(error) => ("info".into(), Some(error.to_string())),
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    if let Some(error) = invalid_filter {
        tracing::error!(error, "RUST_LOG is invalid; using info");
    }

    let args = Args::parse();

    if args.healthcheck {
        let port = args.listen.port();
        let url = format!("http://127.0.0.1:{port}/healthz");
        let response = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()?
            .get(&url)
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await?;
            anyhow::bail!("{url} returned HTTP {status}: {body}");
        }
        return Ok(());
    }

    let canvas = Canvas::new(args.width, args.height)
        .with_context(|| format!("panel dimensions {}x{}", args.width, args.height))?;
    let rate = Rate::new(args.target_fps)
        .with_context(|| format!("target framerate {}", args.target_fps))?;

    let wled = matrix_device::WledClient::new(
        args.wled_url.clone(),
        Duration::from_millis(args.device_timeout_ms),
    )
    .context("WLED base URL")?;

    let engine = Engine::with_limits(
        canvas,
        rate,
        wled,
        args.ddp_addr,
        media_limits(&args)?,
        args.limits.clone(),
    );

    // Without this the reported framerate never changes and rate adaptation has nothing
    // to adapt to. It is part of the running server, not a diagnostic.
    tokio::spawn(run_device_poller(engine.clone()));

    let binaries = MediaBinaries {
        ffmpeg: args.ffmpeg_bin.clone(),
        ffprobe: args.ffprobe_bin.clone(),
    };

    // The plane needs a listener to receive transfers on, and stdio has none — it
    // speaks MCP over pipes to one spawning process and serves no HTTP at all.
    // Refusing the combination beats starting a server that mints descriptors nothing
    // can reach. (What fronts that listener is the operator's choice: a TLS boundary
    // for a public origin, or nothing at all for a private segment an intermediary
    // already reaches in cleartext.)
    if args.stdio && args.file_public_url.is_some() {
        anyhow::bail!(
            "--file-public-url needs the HTTP transport: under --stdio there is no \
             listener to receive a transfer on"
        );
    }

    let files = match &args.file_public_url {
        None => None,
        Some(origin) => {
            let origin = matrix_server::files::validate_public_origin(origin)
                .map_err(|e| anyhow::anyhow!("--file-public-url {e}"))?;
            let plane = matrix_server::files::FilePlane::new(matrix_server::files::FileConfig {
                public_origin: origin.clone(),
                staging_dir: args.file_staging_dir.clone(),
                ttl: Duration::from_secs(args.file_ttl_secs),
                max_staged: args.file_max_staged,
                // The decoder's own ceiling, so an over-size transfer is refused when it
                // is authorized rather than after it has been moved.
                max_source_bytes: engine.media_limits.max_source_bytes,
            })
            .await
            .context("preparing the transfer staging directory")?;

            // Without this, an authorization nobody redeems and a transfer nobody names
            // hold their files until the process exits.
            tokio::spawn(matrix_server::files::run_sweeper(plane.clone()));
            tracing::info!(
                origin = %origin,
                staging = %args.file_staging_dir.display(),
                "transfer plane enabled"
            );
            Some(plane)
        }
    };

    if args.stdio {
        use rmcp::ServiceExt;

        tracing::info!(
            wled = %args.wled_url,
            ddp = %args.ddp_addr,
            canvas = format!("{}x{}", args.width, args.height),
            target_fps = args.target_fps,
            "matrix-server ready (stdio)"
        );

        // The spawning client owns the process lifetime: when it closes stdin the
        // session ends, this returns, and process exit stops the device poller. WLED's
        // realtime timeout then returns the panel to its ambient state.
        let service = matrix_server::mcp::MatrixHandler::new(engine, binaries)
            .serve(rmcp::transport::stdio())
            .await
            .context("starting stdio transport")?;
        service.waiting().await.context("stdio session")?;
        return Ok(());
    }

    let storage = matrix_server::files::s3::Storage::configure().await?;
    anyhow::ensure!(
        storage.is_none() || files.is_some(),
        "S3 requires the file staging plane"
    );
    let app = matrix_server::router(
        engine.clone(),
        binaries,
        args.allowed_hosts.clone(),
        files,
        storage,
    );

    let listener = tokio::net::TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("binding {}", args.listen))?;

    tracing::info!(
        listen = %args.listen,
        wled = %args.wled_url,
        ddp = %args.ddp_addr,
        canvas = format!("{}x{}", args.width, args.height),
        target_fps = args.target_fps,
        "matrix-server ready"
    );

    axum::serve(listener, app).await.context("serving")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn standalone_listener_defaults_to_loopback() {
        let command = Args::command();
        let listen = command
            .get_arguments()
            .find(|argument| argument.get_id() == "listen")
            .expect("listen argument");
        let defaults: Vec<_> = listen
            .get_default_values()
            .iter()
            .map(|value| value.to_str())
            .collect();

        assert_eq!(defaults, [Some("127.0.0.1:8080")]);
    }

    fn args_with(extra: &[&str]) -> Args {
        let mut argv = vec![
            "matrix-server",
            "--wled-url",
            "http://127.0.0.1:1",
            "--ddp-addr",
            "127.0.0.1:4048",
        ];
        argv.extend_from_slice(extra);
        Args::try_parse_from(argv).expect("args parse")
    }

    /// Every setting has to reach the limit it names, in the right unit.
    #[test]
    fn limits_come_from_the_settings() {
        assert_eq!(
            media_limits(&args_with(&[])).expect("defaults"),
            matrix_media::Limits::default()
        );
        let args = args_with(&[
            "--max-source-mb=1",
            "--max-duration-secs=2",
            "--max-source-dimension=3",
            "--max-frames=4",
            "--max-decode-memory-mb=5",
            "--decode-timeout-secs=6",
            "--decoder-address-space-mb=6144",
            "--max-assets=7",
        ]);
        assert_eq!(
            media_limits(&args).expect("limits resolve"),
            matrix_media::Limits {
                max_source_bytes: 1024 * 1024,
                max_duration: Duration::from_secs(2),
                max_source_dimension: 3,
                max_frames: 4,
                max_normalized_bytes: 5 * 1024 * 1024,
                decode_timeout: Duration::from_secs(6),
                decoder_address_space_bytes: 6144 * 1024 * 1024,
            }
        );
        assert_eq!(args.limits.max_assets.get(), 7);
    }

    /// The ceiling has to clear FFmpeg's own startup reservation, not just the frames
    /// it decodes: worker threads are sized from the host's CPU count and each costs a
    /// 64 MiB arena, so a bound covering only an admissible frame refuses every scaled
    /// source on an ordinary host. Measured against an eight-core host, which is what
    /// the default targets.
    #[test]
    fn default_ceiling_clears_startup_reservation_not_just_the_largest_frame() {
        let limits = matrix_media::Limits::default();
        let largest_frame =
            u64::from(limits.max_source_dimension) * u64::from(limits.max_source_dimension) * 3;

        assert!(
            limits.decoder_address_space_bytes >= 2 * 1024 * 1024 * 1024,
            "ceiling {} is below what an eight-core host needs to initialize FFmpeg",
            limits.decoder_address_space_bytes
        );
        assert!(
            limits.decoder_address_space_bytes > largest_frame * 4,
            "ceiling {} leaves no room beyond the largest admissible frame ({largest_frame})",
            limits.decoder_address_space_bytes
        );
    }

    /// A ceiling that admits a frame beyond `max_source_dimension` would make the limit
    /// decorative — the refusal it exists for has to stay reachable.
    #[test]
    fn ceiling_still_refuses_a_frame_beyond_the_admitted_dimension() {
        let limits = matrix_media::Limits::default();
        let pathological = 30_000u64 * 30_000 * 3;

        assert!(
            pathological > limits.decoder_address_space_bytes,
            "a {pathological}-byte frame must not fit under the ceiling"
        );
    }

    #[test]
    fn stdio_flag_defaults_off_and_binds_env() {
        let command = Args::command();
        let stdio = command
            .get_arguments()
            .find(|argument| argument.get_id() == "stdio")
            .expect("stdio argument");

        assert_eq!(
            stdio.get_env().and_then(|env| env.to_str()),
            Some("MATRIX_STDIO")
        );

        let args = Args::try_parse_from([
            "matrix-server",
            "--wled-url",
            "http://192.0.2.10",
            "--ddp-addr",
            "192.0.2.10:4048",
        ])
        .expect("parse without --stdio");
        assert!(!args.stdio);
    }

    #[test]
    fn stdio_rejects_healthcheck() {
        let result = Args::try_parse_from([
            "matrix-server",
            "--stdio",
            "--healthcheck",
            "--wled-url",
            "http://192.0.2.10",
            "--ddp-addr",
            "192.0.2.10:4048",
        ]);

        let error = result.expect_err("--stdio with --healthcheck must be refused");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }
}

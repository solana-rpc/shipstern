//! Setup for the stop tests. Each test sets process environment variables, so each one
//! has its own file, which runs as its own process.

use std::{
    borrow::Cow,
    io::{Read, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use shipstern::{
    config::BufferConfig, sources::FromConfig, Handler, HandlerResult, Pipeline, Runtime,
};
use shipstern_core::{ParseResult, Parser, Prefilter, TransactionUpdate};
use shipstern_jetstream_source::{
    init_process_env, JetstreamSource, JetstreamSourceConfig, ProcessEnvConfig, SlotRangeConfig,
};
use tokio::sync::broadcast;

/// Longer than the first firehose retry, which waits 1 s at turbo pace.
pub const WINDOW: Duration = Duration::from_secs(3);

/// Serve an archive that answers every request with a 503, and count the requests.
pub fn failing_archive(requests: Arc<AtomicUsize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();

    std::thread::spawn(move || {
        for mut socket in listener.incoming().flatten() {
            let mut buf = [0u8; 4096];
            if matches!(socket.read(&mut buf), Ok(n) if n > 0) {
                requests.fetch_add(1, Ordering::SeqCst);
                let _ = socket.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
        }
    });

    format!("http://{address}")
}

pub fn config(
    archive: &str,
    shutdown_signal_tx: Option<broadcast::Sender<()>>,
) -> JetstreamSourceConfig {
    JetstreamSourceConfig {
        archive_url: archive.to_string(),
        range: SlotRangeConfig {
            slot_start: Some(382_320_000),
            slot_end: Some(382_320_005),
            epoch: None,
        },
        threads: 1,
        network: "mainnet".to_string(),
        compact_index_base_url: archive.to_string(),
        network_capacity_mb: 1000,
        sequential: false,
        reverse: false,
        buffer_window_bytes: None,
        stats_interval_slots: 0,
        possible_leader_skipped_tx: None,
        shutdown_signal_tx,
    }
}

///
/// Point the firehose at `config.archive_url` at turbo pace, then build a multi-thread Tokio
/// runtime.
///
/// # Safety
///
/// No other thread may read or write the environment during the call, so keep one test per file.
///
pub unsafe fn setup(config: &JetstreamSourceConfig) -> tokio::runtime::Runtime {
    // SAFETY: the caller keeps other threads off the environment.
    unsafe {
        init_process_env(config);
        std::env::set_var("JETSTREAMER_TURBO", "1");
    }

    assert_eq!(
        std::env::var("JETSTREAMER_HTTP_BASE_URL").as_deref(),
        Ok(config.archive_url.as_str()),
        "init_process_env must wire archive_url to JETSTREAMER_HTTP_BASE_URL"
    );
    ProcessEnvConfig::from_config(config)
        .validate_matches(&ProcessEnvConfig::from_process())
        .expect("process env must match config after init_process_env");

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

// receiver_drop.rs calls the source directly and does not use this.
#[allow(dead_code)]
pub fn runtime(config: JetstreamSourceConfig) -> Runtime<JetstreamSource> {
    Runtime::builder()
        .transaction(Pipeline::new(TxParser, [TxHandler]))
        .try_build_with(
            JetstreamSource::from_config(config),
            BufferConfig::default(),
        )
        .unwrap()
}

pub async fn first_request(requests: &AtomicUsize) {
    while requests.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[derive(Debug, Clone, Copy)]
struct TxParser;

impl Parser for TxParser {
    type Input = TransactionUpdate;
    type Output = ();

    fn id(&self) -> Cow<'static, str> { "stop-test-tx".into() }

    fn prefilter(&self) -> Prefilter { Prefilter::default() }

    async fn parse(&self, _value: &Self::Input) -> ParseResult<Self::Output> { Ok(()) }
}

#[derive(Debug, Clone, Copy)]
struct TxHandler;

impl Handler<(), TransactionUpdate> for TxHandler {
    async fn handle(&self, _value: &(), _raw: &TransactionUpdate) -> HandlerResult<()> { Ok(()) }
}

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

use async_trait::async_trait;
use futures_util::FutureExt;
use jetstreamer_firehose::firehose::{firehose, BlockData, EntryData, OnErrorFn, TransactionData};
use shipstern::{
    sources::{FromConfig, SourceContext, SourceExitStatus, SourceTrait},
    Error as ShipsternError,
};
use shipstern_core::{Filters, Pubkey, TransactionPrefilter};
use tokio::{
    sync::{broadcast, broadcast::error::RecvError, mpsc, mpsc::Sender},
    task::JoinHandle,
};
use tracing::{debug, error, info};
use yellowstone_grpc_proto::{
    geyser::{
        subscribe_update::UpdateOneof, SlotStatus, SubscribeUpdate, SubscribeUpdateBlock,
        SubscribeUpdateBlockMeta, SubscribeUpdateSlot,
    },
    solana::storage::confirmed_block::{BlockHeight, UnixTimestamp},
};

type SharedError = Box<dyn std::error::Error + Send + Sync + 'static>;
type EntryBuffer = HashMap<u64, BTreeMap<usize, EntryData>>;

/// Dedicated side-channel event surfaced for skipped slots during backfill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PossibleLeaderSkippedEvent {
    pub slot: u64,
}

/// Env vars that `jetstreamer-firehose` reads at startup.
///
/// Because `std::env::set_var` is unsound once other threads exist,
/// callers must apply these **before** the async runtime starts.
/// [`connect`] then validates that the process env still matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessEnvConfig {
    pub archive_url: String,
    pub network: String,
    pub compact_index_base_url: String,
    pub network_capacity_mb: String,
}

impl ProcessEnvConfig {
    /// Extract the expected env configuration from a [`JetstreamSourceConfig`].
    pub fn from_config(config: &JetstreamSourceConfig) -> Self {
        Self {
            archive_url: config.archive_url.clone(),
            network: config.network.clone(),
            compact_index_base_url: config.compact_index_base_url.clone(),
            network_capacity_mb: config.network_capacity_mb.to_string(),
        }
    }

    /// Snapshot the *current* process environment.
    pub fn from_process() -> Self {
        Self {
            archive_url: std::env::var("JETSTREAMER_HTTP_BASE_URL").unwrap_or_default(),
            network: std::env::var("JETSTREAMER_NETWORK").unwrap_or_default(),
            compact_index_base_url: std::env::var("JETSTREAMER_COMPACT_INDEX_BASE_URL")
                .unwrap_or_default(),
            network_capacity_mb: std::env::var("JETSTREAMER_NETWORK_CAPACITY_MB")
                .unwrap_or_default(),
        }
    }

    /// Write the values into the process environment.
    ///
    /// # Safety
    ///
    /// Must be called while no other threads are running (i.e. before
    /// the Tokio runtime is created). Calling this after other threads
    /// exist is undefined behaviour on most platforms.
    pub unsafe fn apply(&self) {
        unsafe {
            std::env::set_var("JETSTREAMER_HTTP_BASE_URL", &self.archive_url);
            std::env::set_var("JETSTREAMER_NETWORK", &self.network);
            std::env::set_var(
                "JETSTREAMER_COMPACT_INDEX_BASE_URL",
                &self.compact_index_base_url,
            );
            std::env::set_var("JETSTREAMER_NETWORK_CAPACITY_MB", &self.network_capacity_mb);
        }
    }

    /// Return `Ok(())` if `self` matches `actual`, or a descriptive error.
    pub fn validate_matches(&self, actual: &ProcessEnvConfig) -> Result<(), Error> {
        let mut mismatches = Vec::new();

        if self.archive_url != actual.archive_url {
            mismatches.push(format!(
                "JETSTREAMER_HTTP_BASE_URL: expected {:?}, got {:?}",
                self.archive_url, actual.archive_url
            ));
        }
        if self.network != actual.network {
            mismatches.push(format!(
                "JETSTREAMER_NETWORK: expected {:?}, got {:?}",
                self.network, actual.network
            ));
        }
        if self.compact_index_base_url != actual.compact_index_base_url {
            mismatches.push(format!(
                "JETSTREAMER_COMPACT_INDEX_BASE_URL: expected {:?}, got {:?}",
                self.compact_index_base_url, actual.compact_index_base_url
            ));
        }
        if self.network_capacity_mb != actual.network_capacity_mb {
            mismatches.push(format!(
                "JETSTREAMER_NETWORK_CAPACITY_MB: expected {:?}, got {:?}",
                self.network_capacity_mb, actual.network_capacity_mb
            ));
        }

        if mismatches.is_empty() {
            Ok(())
        } else {
            Err(Error::EnvMismatch(mismatches.join("; ")))
        }
    }
}

/// Set the jetstreamer-firehose env vars from `config`.
///
/// # Safety
///
/// Must be called **before** the Tokio runtime (or any other threads)
/// are started. The canonical call-site is the top of `fn main()`,
/// before `#[tokio::main]` or `Runtime::new()`.
///
/// ## Example
///
/// ```rust, ignore
/// fn main() -> anyhow::Result<()> {
///     // … parse CLI / config …
///     unsafe { shipstern_jetstream_source::init_process_env(&config) };
///     tokio_main(config)
/// }
///
/// #[tokio::main]
/// async fn tokio_main(config: JetstreamSourceConfig) -> anyhow::Result<()> {
///     // … build runtime, connect, etc. …
/// }
/// ```
pub unsafe fn init_process_env(config: &JetstreamSourceConfig) {
    let env_config = ProcessEnvConfig::from_config(config);
    unsafe { env_config.apply() };
}

/// Filter IDs bucketed by the `UpdateOneof` variant each one actually consumes.
///
/// The runtime dispatches by variant: `UpdateOneof::Block` only ever reaches
/// block pipelines, `BlockMeta` only block-meta pipelines, and so on. A
/// `block_meta` filter ID riding along on a `Block` update matches no pipeline
/// and is dropped, so every bucket needs its own emission.
#[derive(Debug, Default)]
struct FilterMatches {
    block: Vec<String>,
    block_meta: Vec<String>,
    slot: Vec<String>,
    transaction: Vec<(String, TransactionPrefilter)>,
    /// True iff any block filter requested `include_entries`. When false we
    /// skip the per-entry buffering work entirely.
    wants_entries: bool,
}

fn shutdown_interrupted_error() -> SharedError {
    Box::new(std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "shutdown requested",
    ))
}

fn transaction_matches(filter: &TransactionPrefilter, tx_data: &TransactionData) -> bool {
    let is_failed = tx_data.transaction_status_meta.status.is_err();
    if filter
        .failed
        .is_some_and(|want_failed| want_failed != is_failed)
    {
        return false;
    }

    if filter
        .vote
        .is_some_and(|want_vote| want_vote != tx_data.is_vote)
    {
        return false;
    }

    if let Some(signature) = &filter.signature {
        let mut decoded = [0u8; 64];
        let matches_signature = shipstern_core::bs58::decode(signature).onto(&mut decoded)
            == Ok(64)
            && tx_data.signature.as_ref() == decoded.as_slice();
        if !matches_signature {
            return false;
        }
    }

    let needs_keys = !filter.accounts_include.is_empty()
        || !filter.cuckoo_accounts_include.is_empty()
        || !filter.accounts_required.is_empty()
        || !filter.accounts_exclude.is_empty();
    if !needs_keys {
        return true;
    }

    let keys = || {
        tx_data
            .transaction
            .message
            .static_account_keys()
            .iter()
            .chain(&tx_data.transaction_status_meta.loaded_addresses.writable)
            .chain(&tx_data.transaction_status_meta.loaded_addresses.readonly)
            .map(|k| Pubkey::new(k.to_bytes()))
    };

    let has_include =
        !filter.accounts_include.is_empty() || !filter.cuckoo_accounts_include.is_empty();
    if has_include {
        let included = (!filter.accounts_include.is_empty()
            && keys().any(|k| filter.accounts_include.contains(&k)))
            || (!filter.cuckoo_accounts_include.is_empty()
                && keys().any(|k| filter.cuckoo_accounts_include.contains(&k)));
        if !included {
            return false;
        }
    }

    if !filter.accounts_required.is_empty()
        && !filter
            .accounts_required
            .iter()
            .all(|required| keys().any(|k| k == *required))
    {
        return false;
    }

    if !filter.accounts_exclude.is_empty() && keys().any(|k| filter.accounts_exclude.contains(&k)) {
        return false;
    }

    true
}

struct ShipsternStreamHandler {
    tx: Sender<Result<SubscribeUpdate, yellowstone_grpc_proto::tonic::Status>>,
    skipped_slots_tx: Option<mpsc::Sender<PossibleLeaderSkippedEvent>>,
    // Cache matching filters to avoid iteration per item
    block_matches: Vec<String>,
    block_meta_matches: Vec<String>,
    slot_matches: Vec<String>,
    transaction_filters: Vec<(String, TransactionPrefilter)>,
    wants_entries: bool,
    // Per-slot entries from `on_entry`, drained when the slot's block is emitted.
    // Keyed by `entry_index` so retrying an incomplete slot overwrites replayed
    // entries instead of duplicating them.
    entry_buffer: Mutex<EntryBuffer>,
    // The firehose retries a failed callback with no limit, so a closed `tx`
    // or fatal error has to stop it through its shutdown signal.
    shutdown: broadcast::Sender<()>,
    shutdown_requested: AtomicBool,
    // A failed side-channel send stops the firehose before the range ends.
    side_channel_closed: AtomicBool,
    // A poisoned entry buffer stops the firehose before the range ends.
    entry_buffer_poisoned: AtomicBool,
}

impl ShipsternStreamHandler {
    fn new(
        tx: Sender<Result<SubscribeUpdate, yellowstone_grpc_proto::tonic::Status>>,
        skipped_slots_tx: Option<mpsc::Sender<PossibleLeaderSkippedEvent>>,
        filters: Filters,
    ) -> Self {
        let matches = Self::precalculate_filters(&filters);

        info!(
            block_filters = matches.block.len(),
            block_meta_filters = matches.block_meta.len(),
            slot_filters = matches.slot.len(),
            transaction_filters = matches.transaction.len(),
            wants_entries = matches.wants_entries,
            "Initialized ShipsternStreamHandler with cached filters"
        );

        let FilterMatches {
            block: block_matches,
            block_meta: block_meta_matches,
            slot: slot_matches,
            transaction: transaction_filters,
            wants_entries,
        } = matches;

        Self {
            tx,
            skipped_slots_tx,
            block_matches,
            block_meta_matches,
            slot_matches,
            transaction_filters,
            wants_entries,
            entry_buffer: Mutex::new(HashMap::new()),
            shutdown: broadcast::channel(16).0,
            shutdown_requested: AtomicBool::new(false),
            side_channel_closed: AtomicBool::new(false),
            entry_buffer_poisoned: AtomicBool::new(false),
        }
    }

    fn signal_shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::SeqCst);
        let _ = self.shutdown.send(());
    }

    fn wants_blocks(&self) -> bool {
        !self.block_matches.is_empty()
            || !self.block_meta_matches.is_empty()
            || !self.slot_matches.is_empty()
            || self.skipped_slots_tx.is_some()
    }

    fn wants_transactions(&self) -> bool { !self.transaction_filters.is_empty() }

    /// The source's exit status, from the firehose result and what the callbacks saw.
    fn exit_status<E: std::fmt::Debug>(
        &self,
        result: Result<(), (E, u64)>,
        start_slot: u64,
        end_slot: u64,
    ) -> Result<SourceExitStatus, Error> {
        exit_status(
            self.tx.is_closed(),
            self.side_channel_closed.load(Ordering::Relaxed),
            self.entry_buffer_poisoned.load(Ordering::Relaxed),
            result,
            start_slot,
            end_slot,
        )
    }

    fn precalculate_filters(filters: &Filters) -> FilterMatches {
        let mut matches = FilterMatches::default();

        for (filter_id, prefilter) in &filters.parsers_filters {
            if prefilter.account.is_some() {
                tracing::warn!(%filter_id, "The jetstreamer source sends no account updates");
            }

            // 1. Block matches. Only a `block` prefilter consumes `UpdateOneof::Block`.
            if let Some(block_filter) = &prefilter.block {
                if block_filter.include_accounts {
                    tracing::warn!(
                        %filter_id,
                        "The jetstreamer source does not populate block accounts"
                    );
                }
                if block_filter.include_transactions {
                    tracing::warn!(
                        %filter_id,
                        "The jetstreamer source does not populate block transactions"
                    );
                }
                if !block_filter.accounts_include.is_empty()
                    || !block_filter.cuckoo_accounts_include.is_empty()
                {
                    tracing::warn!(
                        %filter_id,
                        "The jetstreamer source does not filter blocks by account"
                    );
                }

                if block_filter.include_transactions
                    || block_filter.include_accounts
                    || block_filter.include_entries
                {
                    matches.block.push(filter_id.clone());
                    if block_filter.include_entries {
                        matches.wants_entries = true;
                    }
                }
            }

            // 2. Block-meta and slot matches get their own updates. Bucketing them
            // under `block` would attach their IDs to `UpdateOneof::Block`, which
            // the runtime routes only to block pipelines, dropping them silently.
            if prefilter.block_meta.is_some() {
                matches.block_meta.push(filter_id.clone());
            }
            if prefilter.slot.is_some() {
                matches.slot.push(filter_id.clone());
            }
            // 3. Block-footer matches. The jetstreamer source does not send block footers, so
            // any filter for them is effectively ignored. ( change this if the source starts sending block footers)
            if prefilter.block_footer.is_some() {
                tracing::warn!(%filter_id, "The jetstreamer source sends no block footers");
            }

            // 4. Transaction matches. Prefilters are retained and evaluated per transaction
            // before protobuf conversion.
            if let Some(tx_filter) = &prefilter.transaction {
                if tx_filter.token_accounts.is_some() {
                    tracing::warn!(
                        %filter_id,
                        "The jetstreamer source does not support token_accounts filtering; \
                         matching account keys only"
                    );
                }
                matches
                    .transaction
                    .push((filter_id.clone(), tx_filter.clone()));
            }
        }

        matches
    }

    /// Wrap `update_oneof` in a [`SubscribeUpdate`] addressed to `filters` and
    /// hand it to the runtime. A closed channel returns [`Error::ChannelSend`] and
    /// signals the firehose to stop.
    async fn send(
        &self,
        filters: Vec<String>,
        update_oneof: UpdateOneof,
    ) -> Result<(), SharedError> {
        let update = SubscribeUpdate {
            filters,
            update_oneof: Some(update_oneof),
            created_at: Some(yellowstone_grpc_proto::prost_types::Timestamp::from(
                std::time::SystemTime::now(),
            )),
        };

        let mut shutdown_rx = self.shutdown.subscribe();
        if self.shutdown_requested.load(Ordering::SeqCst) {
            return Err(shutdown_interrupted_error());
        }

        tokio::select! {
            biased;
            _ = shutdown_rx.recv() => Err(shutdown_interrupted_error()),
            res = self.tx.send(Ok(update)) => res.map_err(|e| {
                self.signal_shutdown();

                let error_msg = format!("Failed to send update: {}", e);
                error!("{}", error_msg);
                Box::new(Error::ChannelSend(error_msg)) as SharedError
            }),
        }
    }

    /// Lock `entry_buffer`, converting a poisoned mutex into a structured
    /// error instead of panicking inside the hot streaming loop.
    fn lock_entry_buffer(&self) -> Result<std::sync::MutexGuard<'_, EntryBuffer>, SharedError> {
        self.entry_buffer.lock().map_err(|poison| {
            self.entry_buffer_poisoned.store(true, Ordering::Relaxed);
            self.signal_shutdown();
            error!(
                error = %poison,
                "entry_buffer mutex poisoned; another task panicked while holding the lock"
            );
            Box::new(Error::EntryBufferPoisoned(poison.to_string())) as SharedError
        })
    }

    async fn process_entry(&self, entry: EntryData) -> Result<(), SharedError> {
        if !self.wants_entries {
            return Ok(());
        }

        let slot = entry.slot;
        {
            let mut buf = self.lock_entry_buffer()?;
            buf.entry(slot)
                .or_default()
                .insert(entry.entry_index, entry);
        }

        Ok(())
    }

    async fn process_block(&self, block: BlockData) -> Result<(), SharedError> {
        debug!(slot = block.slot(), "Processing block");

        match block {
            BlockData::Block {
                parent_slot,
                parent_blockhash,
                slot,
                blockhash,
                rewards,
                block_time,
                block_height,
                executed_transaction_count,
                entry_count,
                commission_rate_in_basis_points: _,
                block_markers: _,
                block_id: _,
            } => {
                // Always drain, even when nothing consumes the entries: a slot
                // whose buffer is left behind pins its entries for the rest of
                // the run.
                let buffered = if self.wants_entries {
                    self.lock_entry_buffer()?.remove(&slot).unwrap_or_default()
                } else {
                    BTreeMap::new()
                };

                if self.block_matches.is_empty()
                    && self.block_meta_matches.is_empty()
                    && self.slot_matches.is_empty()
                {
                    debug!(
                        slot,
                        "No block, block-meta, or slot filters interested; skipping"
                    );
                    return Ok(());
                }

                if !self.block_matches.is_empty() {
                    if self.wants_entries && buffered.len() as u64 != entry_count {
                        debug!(
                            slot,
                            buffered = buffered.len(),
                            entry_count,
                            "Buffered entry count differs from block entry_count"
                        );
                    }

                    debug!(
                        slot,
                        filters = ?self.block_matches,
                        "Sending block update with {} filter matches",
                        self.block_matches.len()
                    );

                    self.send(
                        self.block_matches.clone(),
                        UpdateOneof::Block(SubscribeUpdateBlock {
                            slot,
                            blockhash: blockhash.to_string(),
                            rewards: Some(convert::keyed_rewards(&rewards)),
                            block_time: block_time.map(|bt| UnixTimestamp { timestamp: bt }),
                            block_height: block_height.map(|bh| BlockHeight { block_height: bh }),
                            executed_transaction_count,
                            transactions: vec![],
                            updated_account_count: 0,
                            accounts: vec![],
                            entries: convert::entries(buffered.into_values()),
                            entries_count: entry_count,
                            parent_slot,
                            parent_blockhash: parent_blockhash.to_string(),
                            // Old Faithful keeps one finalized block per slot, so the slot
                            // stands in for the bank ID.
                            bank_id: slot,
                        }),
                    )
                    .await?;
                }

                if !self.block_meta_matches.is_empty() {
                    debug!(
                        slot,
                        filters = ?self.block_meta_matches,
                        "Sending block meta update with {} filter matches",
                        self.block_meta_matches.len()
                    );

                    self.send(
                        self.block_meta_matches.clone(),
                        UpdateOneof::BlockMeta(SubscribeUpdateBlockMeta {
                            slot,
                            blockhash: blockhash.to_string(),
                            rewards: Some(convert::keyed_rewards(&rewards)),
                            block_time: block_time.map(|bt| UnixTimestamp { timestamp: bt }),
                            block_height: block_height.map(|bh| BlockHeight { block_height: bh }),
                            parent_slot,
                            parent_blockhash: parent_blockhash.to_string(),
                            executed_transaction_count,
                            entries_count: entry_count,
                            bank_id: slot,
                        }),
                    )
                    .await?;
                }

                if !self.slot_matches.is_empty() {
                    debug!(
                        slot,
                        filters = ?self.slot_matches,
                        "Sending slot update with {} filter matches",
                        self.slot_matches.len()
                    );

                    // Old Faithful only carries finalized history, so a replayed slot has one
                    // status transition; intermediate ones can't be produced here.
                    self.send(
                        self.slot_matches.clone(),
                        UpdateOneof::Slot(SubscribeUpdateSlot {
                            slot,
                            parent: Some(parent_slot),
                            status: SlotStatus::SlotFinalized as i32,
                            dead_error: None,
                            bank_id: Some(slot),
                        }),
                    )
                    .await?;
                }
            },
            BlockData::PossibleLeaderSkipped { slot } => {
                debug!(
                    slot,
                    "Surfacing possibly leader-skipped slot on side channel"
                );

                if let Some(skipped_slots_tx) = &self.skipped_slots_tx {
                    let mut shutdown_rx = self.shutdown.subscribe();
                    if self.shutdown_requested.load(Ordering::SeqCst) {
                        return Err(shutdown_interrupted_error());
                    }

                    tokio::select! {
                        biased;
                        _ = shutdown_rx.recv() => {
                            return Err(shutdown_interrupted_error());
                        },
                        res = skipped_slots_tx.send(PossibleLeaderSkippedEvent { slot }) => {
                            res.map_err(|e| {
                                self.side_channel_closed.store(true, Ordering::Relaxed);
                                self.signal_shutdown();

                                let error_msg =
                                    format!("Failed to send possible leader-skipped slot: {}", e);
                                error!("{}", error_msg);
                                Box::new(Error::ChannelSend(error_msg)) as SharedError
                            })?;
                        },
                    }
                }
            },
        }

        Ok(())
    }

    async fn process_transaction(&self, tx_data: TransactionData) -> Result<(), SharedError> {
        debug!(
            signature = ?tx_data.signature,
            slot = tx_data.slot,
            index = tx_data.transaction_slot_index,
            is_vote = tx_data.is_vote,
            "Processing transaction"
        );

        if self.transaction_filters.is_empty() {
            debug!(
                signature = ?tx_data.signature,
                slot = tx_data.slot,
                "No transaction filters configured, skipping transaction"
            );
            return Ok(());
        }

        let matched_filters: Vec<String> = self
            .transaction_filters
            .iter()
            .filter(|(_, prefilter)| transaction_matches(prefilter, &tx_data))
            .map(|(filter_id, _)| filter_id.clone())
            .collect();

        if matched_filters.is_empty() {
            debug!(
                signature = ?tx_data.signature,
                slot = tx_data.slot,
                "No filters matched, skipping transaction"
            );
            return Ok(());
        }

        // Create transaction info structure
        let transaction_info = Some(
            yellowstone_grpc_proto::geyser::SubscribeUpdateTransactionInfo {
                signature: tx_data.signature.as_ref().to_vec(),
                is_vote: tx_data.is_vote,
                transaction: Some(convert::transaction(tx_data.transaction)),
                meta: Some(convert::transaction_status_meta(
                    tx_data.transaction_status_meta,
                )),
                index: tx_data.transaction_slot_index as u64,
            },
        );

        debug!(
            slot = tx_data.slot,
            filters = ?matched_filters,
            "Sending transaction update with {} filter matches",
            matched_filters.len()
        );

        self.send(
            matched_filters,
            UpdateOneof::Transaction(yellowstone_grpc_proto::geyser::SubscribeUpdateTransaction {
                slot: tx_data.slot,
                transaction: transaction_info,
                bank_id: tx_data.slot,
            }),
        )
        .await
    }
}

/// Jetstream source configuration
#[derive(Debug, Clone, serde::Deserialize, clap::Args)]
#[serde(rename_all = "kebab-case")]
pub struct JetstreamSourceConfig {
    /// Old Faithful archive URL
    #[arg(long, env)]
    pub archive_url: String,

    /// Slot range configuration
    #[command(flatten)]
    pub range: SlotRangeConfig,

    /// Number of parallel threads
    #[arg(long, env, default_value = "4")]
    pub threads: usize,

    /// Network name (mainnet, testnet, devnet)
    #[arg(long, env, default_value = "mainnet")]
    pub network: String,

    /// Compact index base URL
    #[arg(long, env, default_value = "https://files.old-faithful.net")]
    pub compact_index_base_url: String,

    /// Network capacity in MB
    #[arg(long, env, default_value = "1000")]
    pub network_capacity_mb: usize,

    /// Sequential mode: single firehose worker thread with parallel ripget
    /// downloads. Required by upstream for the high-throughput (≥150k TPS)
    /// path; `threads` then configures ripget range concurrency.
    #[arg(long, env, default_value = "false")]
    #[serde(default)]
    pub sequential: bool,

    /// Process epochs from highest to lowest. Slots within an epoch stay ascending,
    /// since a CAR archive only streams forward. Upstream also turns on
    /// `sequential`, so this forfeits the multi-threaded path.
    #[arg(long, env, default_value = "false")]
    #[serde(default)]
    pub reverse: bool,

    /// Ripget hot/cold window size in bytes when sequential mode is active
    /// (`sequential` or `reverse` set). Ignored otherwise. `None` falls back to
    /// [`DEFAULT_SEQUENTIAL_BUFFER_WINDOW_BYTES`]; set it explicitly for a
    /// larger window on a fast link.
    #[arg(long, env)]
    #[serde(default)]
    pub buffer_window_bytes: Option<u64>,

    /// Emit a structured progress stats line every N slots, sourced from
    /// upstream `firehose` `StatsTracking` aggregates (blocks, transactions,
    /// entries, leader-skipped slots). `0` disables progress logging.
    #[arg(long, env, default_value = "10000")]
    #[serde(default = "default_stats_interval_slots")]
    pub stats_interval_slots: u64,

    /// Optional side channel for `PossibleLeaderSkipped` events. Keep the receiver until `connect`
    /// returns: a send to a dropped receiver stops the firehose, and `connect` returns an error.
    #[serde(skip)]
    #[arg(skip)]
    pub possible_leader_skipped_tx: Option<mpsc::Sender<PossibleLeaderSkippedEvent>>,

    /// Cooperative shutdown for upstream `firehose()`: broadcasting `()` unwinds it
    /// at the next slot boundary. A `Sender` keeps the config `Clone`; `connect()`
    /// subscribes its own receiver.
    #[serde(skip)]
    #[arg(skip)]
    pub shutdown_signal_tx: Option<broadcast::Sender<()>>,
}

fn default_stats_interval_slots() -> u64 { 10_000 }

/// Ripget window used in sequential mode when the caller sets none.
///
/// Ripget must fill the whole window before the first block, within upstream's
/// 180s header timeout. Its RAM-derived default (up to 4 GiB) can't fill in time on a
/// big host. Measured against files.old-faithful.net at ~7 MiB/s, 5 slots:
///
/// ```text, ignore
///    64 MiB ->   9.5s
///   256 MiB ->  33.6s
///     1 GiB -> 145.6s
///   2.4 GiB -> never completes (180s timeout)
/// ```
pub const DEFAULT_SEQUENTIAL_BUFFER_WINDOW_BYTES: u64 = 256 * 1024 * 1024;

/// Resolve the ripget window handed to `firehose()`. An explicit value is
/// returned as-is (upstream ignores one below 2); otherwise the default applies
/// only in sequential or reverse mode.
///
/// Example output:
///
/// ```text, ignore
/// (seq: false, rev: false, cfg: None)       -> None
/// (seq: true,  rev: false, cfg: None)       -> Some(268435456)
/// (seq: false, rev: true,  cfg: None)       -> Some(268435456)
/// (seq: true,  rev: false, cfg: Some(4096)) -> Some(4096)
/// ```
pub fn effective_buffer_window_bytes(
    sequential: bool,
    reverse: bool,
    configured: Option<u64>,
) -> Option<u64> {
    configured.or_else(|| (sequential || reverse).then_some(DEFAULT_SEQUENTIAL_BUFFER_WINDOW_BYTES))
}

/// Configuration for slot ranges or epochs
#[derive(Debug, Clone, serde::Deserialize, clap::Args)]
#[serde(rename_all = "kebab-case")]
pub struct SlotRangeConfig {
    /// Start slot (conflicts with epoch)
    #[arg(long, env, conflicts_with = "epoch")]
    pub slot_start: Option<u64>,

    /// End slot (requires slot_start, conflicts with epoch)
    #[arg(long, env, requires = "slot_start", conflicts_with = "epoch")]
    pub slot_end: Option<u64>,

    /// Epoch number (conflicts with slot_start)
    #[arg(long, env, conflicts_with = "slot_start")]
    pub epoch: Option<u64>,
}

impl SlotRangeConfig {
    /// Convert configuration to a half-open `[start, end)` slot range, as
    /// `firehose()` expects. Epoch mode covers the whole epoch; in explicit mode
    /// `slot_end` is exclusive.
    pub fn to_slot_range(&self) -> Result<(u64, u64), Error> {
        match (self.slot_start, self.slot_end, self.epoch) {
            (Some(start), Some(end), None) => {
                if start >= end {
                    return Err(Error::InvalidConfig(
                        "slot_start must be < slot_end (slot_end is exclusive)".into(),
                    ));
                }
                Ok((start, end))
            },
            (None, None, Some(epoch)) => {
                const SLOTS_PER_EPOCH: u64 = 432_000;
                let start = epoch.checked_mul(SLOTS_PER_EPOCH).ok_or_else(|| {
                    Error::InvalidConfig(format!("epoch {epoch} overflows slot range start"))
                })?;
                let end = start.checked_add(SLOTS_PER_EPOCH).ok_or_else(|| {
                    Error::InvalidConfig(format!("epoch {epoch} overflows slot range end"))
                })?;
                info!(
                    epoch,
                    start_slot = start,
                    end_slot_exclusive = end,
                    "Resolved epoch to slot range"
                );
                Ok((start, end))
            },
            _ => Err(Error::InvalidConfig(
                "Must specify either (slot_start + slot_end) or epoch, not both".into(),
            )),
        }
    }
}

///
/// Jetstream source for historical Solana data streaming
///
/// Mainnet archives up to slot 459,652,999 hold consensus vote transactions. Blocks from slot
/// 459,653,000, after the Alpenglow switch, hold none.
///
#[derive(Debug)]
pub struct JetstreamSource {
    config: JetstreamSourceConfig,
}

impl FromConfig for JetstreamSource {
    type Config = JetstreamSourceConfig;

    fn from_config(config: Self::Config) -> Self { Self { config } }
}

#[async_trait]
impl SourceTrait for JetstreamSource {
    async fn connect(&self, ctx: SourceContext) -> Result<SourceExitStatus, ShipsternError> {
        let SourceContext { filters, tx, .. } = ctx;
        let config = self.config.clone();

        // jetstreamer-firehose reads configuration exclusively through env vars.
        // The caller must have set them *before* the runtime started via
        // `init_process_env()`. We only validate here — no mutation.
        {
            let expected = ProcessEnvConfig::from_config(&config);
            expected.validate_matches(&ProcessEnvConfig::from_process())?;
        }

        // `reverse` implies sequential upstream, so it also makes the window
        // meaningful — only warn when neither mode is active.
        if config.buffer_window_bytes.is_some() && !config.sequential && !config.reverse {
            tracing::warn!(
                "`buffer_window_bytes` is set but neither `sequential` nor `reverse` is enabled; \
                 the value will be ignored by jetstreamer-firehose"
            );
        }

        match Self::stream_loop(config, filters, tx).await {
            Ok(status) => Ok(status),
            Err(e) => {
                error!(error = %e, "Jetstream streaming failed");
                Err(e.into())
            },
        }
    }
}

/// Log a firehose progress pulse from upstream's `StatsTracking` aggregates. It
/// fires once per worker crossing a `stats_interval_slots` boundary, so
/// `thread_id` names the worker.
///
/// Example output:
///
/// ```text, ignore
/// INFO Firehose progress thread_id=2 slots=20000 blocks=19987 transactions=4821334 entries=20000 leader_skipped_slots=13 tps=152000
/// ```
fn log_firehose_stats(
    thread_id: usize,
    stats: jetstreamer_firehose::firehose::Stats,
) -> futures_util::future::BoxFuture<'static, Result<(), SharedError>> {
    async move {
        let elapsed = stats.time_since_last_pulse.as_secs_f64();
        let tps = if elapsed > 0.0 {
            (stats.transactions_since_last_pulse as f64 / elapsed).round() as u64
        } else {
            0
        };

        info!(
            thread_id,
            slots = stats.slots_processed,
            blocks = stats.blocks_processed,
            transactions = stats.transactions_processed,
            entries = stats.entries_processed,
            leader_skipped_slots = stats.leader_skipped_slots,
            tps,
            "Firehose progress"
        );

        Ok(())
    }
    .boxed()
}

impl JetstreamSource {
    async fn stream_loop(
        config: JetstreamSourceConfig,
        filters: Filters,
        tx: Sender<Result<SubscribeUpdate, yellowstone_grpc_proto::tonic::Status>>,
    ) -> Result<SourceExitStatus, Error> {
        let (start_slot, end_slot) = config.range.to_slot_range().map_err(|e| {
            Error::SlotRangeResolution(format!(
                "Failed to resolve slot range from config {:?}: {}",
                config.range, e
            ))
        })?;

        info!(
            start_slot,
            end_slot,
            archive_url = %config.archive_url,
            threads = config.threads,
            "Starting Jetstream historical replay"
        );

        if tx.is_closed() {
            info!("Receiver dropped, Jetstream replay stopped");
            return Ok(SourceExitStatus::ReceiverDropped);
        }

        let handler = Arc::new(ShipsternStreamHandler::new(
            tx.clone(),
            config.possible_leader_skipped_tx.clone(),
            filters.clone(),
        ));

        let on_block = if handler.wants_blocks() {
            let handler_on_block = handler.clone();
            Some(move |_thread_id: usize, block: BlockData| {
                let handler_callback = handler_on_block.clone();
                async move { handler_callback.process_block(block).await }.boxed()
            })
        } else {
            None
        };

        let on_tx = if handler.wants_transactions() {
            let handler_on_tx = handler.clone();
            Some(move |_thread_id: usize, tx: TransactionData| {
                let handler_callback = handler_on_tx.clone();
                async move { handler_callback.process_transaction(tx).await }.boxed()
            })
        } else {
            None
        };

        // Register an `on_entry` callback only when at least one filter requested
        // entries; otherwise let the firehose skip entry decoding entirely.
        let on_entry = if handler.wants_entries {
            let handler_on_entry = handler.clone();
            Some(move |_thread_id: usize, entry: EntryData| {
                let handler_callback = handler_on_entry.clone();
                async move { handler_callback.process_entry(entry).await }.boxed()
            })
        } else {
            None
        };

        let shutdown_signal = handler.shutdown.subscribe();

        // The guard signals on every exit, so the firehose must not get the caller's channel.
        // A signal sent before firehose() resubscribes is lost, so keep forwarding for a re-send.
        let forwarder = config.shutdown_signal_tx.as_ref().map(|tx| {
            let mut caller_signal = tx.subscribe();
            let forwarder_handler = handler.clone();

            tokio::spawn(async move {
                while let Ok(()) | Err(RecvError::Lagged(_)) = caller_signal.recv().await {
                    forwarder_handler.signal_shutdown();
                }
            })
        });

        // Watch for `rx` dropping during retries or quiet periods when no update is sent.
        let receiver_watcher = {
            let tx = tx.clone();
            let watcher_handler = handler.clone();

            tokio::spawn(async move {
                tx.closed().await;
                watcher_handler.signal_shutdown();

                // A signal sent before firehose() resubscribes is missed; keep nudging until
                // `ShutdownOnDrop` aborts this task.
                let mut interval = tokio::time::interval(std::time::Duration::from_millis(100));
                interval.tick().await;
                loop {
                    interval.tick().await;
                    watcher_handler.signal_shutdown();
                }
            })
        };

        // The runtime aborts this task, but the firehose workers and helper tasks are
        // detached tasks. Stop them when this future drops.
        let _stop_workers = ShutdownOnDrop {
            handler: handler.clone(),
            forwarder,
            receiver_watcher,
        };

        // `stats_interval_slots == 0` disables stats, which also avoids upstream's
        // unguarded `slot % interval`.
        let stats_tracking = (config.stats_interval_slots != 0).then_some(
            jetstreamer_firehose::firehose::StatsTracking {
                on_stats: log_firehose_stats,
                tracking_interval_slots: config.stats_interval_slots,
            },
        );

        // Upstream's default window can be too large to download inside its own
        // header-read timeout, which hangs the run. Use a bounded default.
        let buffer_window_bytes = effective_buffer_window_bytes(
            config.sequential,
            config.reverse,
            config.buffer_window_bytes,
        );

        if config.buffer_window_bytes.is_none() && (config.sequential || config.reverse) {
            info!(
                buffer_window_bytes = DEFAULT_SEQUENTIAL_BUFFER_WINDOW_BYTES,
                "sequential mode active with no explicit buffer window; using the vixen default \
                 instead of upstream's RAM-derived one"
            );
        }

        let result = firehose(
            config.threads as u64,
            config.sequential,
            config.reverse,
            buffer_window_bytes,
            start_slot..end_slot,
            on_block,
            on_tx,
            on_entry,
            None::<jetstreamer_firehose::firehose::OnRewardFn>,
            None::<OnErrorFn>,
            stats_tracking,
            Some(shutdown_signal),
        )
        .await;

        handler.exit_status(result, start_slot, end_slot)
    }
}

/// Sends the firehose shutdown signal and stops helper tasks when dropped.
struct ShutdownOnDrop {
    handler: Arc<ShipsternStreamHandler>,
    forwarder: Option<JoinHandle<()>>,
    receiver_watcher: JoinHandle<()>,
}

impl Drop for ShutdownOnDrop {
    fn drop(&mut self) {
        self.handler.signal_shutdown();

        if let Some(forwarder) = &self.forwarder {
            forwarder.abort();
        }
        self.receiver_watcher.abort();
    }
}

/// Map the firehose result to the source's exit status. A closed receiver means the runtime
/// stopped, so it wins over the firehose result. A closed side channel or poisoned entry buffer
/// cut the range short, so the run fails.
fn exit_status<E: std::fmt::Debug>(
    receiver_closed: bool,
    side_channel_closed: bool,
    entry_buffer_poisoned: bool,
    result: Result<(), (E, u64)>,
    start_slot: u64,
    end_slot: u64,
) -> Result<SourceExitStatus, Error> {
    if receiver_closed {
        info!("Receiver dropped, Jetstream replay stopped");

        return Ok(SourceExitStatus::ReceiverDropped);
    }

    if side_channel_closed {
        return Err(Error::ChannelSend(
            "possible_leader_skipped_tx receiver dropped before the range ended".to_owned(),
        ));
    }

    if entry_buffer_poisoned {
        return Err(Error::EntryBufferPoisoned(
            "entry_buffer mutex poisoned during replay".to_owned(),
        ));
    }

    if let Err((error, slot)) = result {
        let error_msg = format!("{:?}", error);
        if error_msg.contains("incomplete frame") {
            error!(
                slot,
                error = %error_msg,
                "Corrupted CAR file detected"
            );
            return Err(Error::Jetstreamer(format!(
                "Corrupted data at slot {}: {}. Try a different epoch or slot range.",
                slot, error_msg
            )));
        }

        return Err(Error::Jetstreamer(format!(
            "Firehose error at slot {}: {:?}",
            slot, error
        )));
    }

    info!(
        start_slot,
        end_slot, "Jetstream historical replay completed successfully"
    );
    Ok(SourceExitStatus::Completed)
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Plugin execution error: {0}")]
    PluginExecution(String),

    #[error("Data conversion error: {0}")]
    DataConversion(String),

    #[error("Channel send error: {0}")]
    ChannelSend(String),

    #[error("Thread join error: {0}")]
    ThreadJoin(String),

    #[error("Invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("Slot range resolution error: {0}")]
    SlotRangeResolution(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Jetstreamer firehose error: {0}")]
    Jetstreamer(String),

    #[error("Process env does not match config (did you call init_process_env?): {0}")]
    EnvMismatch(String),

    #[error("Entry buffer mutex poisoned: {0}")]
    EntryBufferPoisoned(String),
}

impl From<Error> for ShipsternError {
    fn from(e: Error) -> Self {
        match e {
            Error::Io(io_err) => ShipsternError::Io(io_err),
            // ShipsternError only exposes an Io variant for generic errors.
            // Wrap with `io::Error::other` but preserve the original error as
            // the source (via `Box<dyn Error>`) so callers can still downcast.
            other => ShipsternError::Io(std::io::Error::other(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_slot_ranges_are_rejected() {
        for (start, end, epoch) in [
            (Some(100), Some(50), None),       // end before start
            (Some(100), Some(100), None),      // empty range
            (Some(100), Some(200), Some(800)), // both slots and epoch
        ] {
            let config = SlotRangeConfig {
                slot_start: start,
                slot_end: end,
                epoch,
            };
            assert!(
                config.to_slot_range().is_err(),
                "{start:?}..{end:?} epoch {epoch:?}"
            );
        }
    }

    #[test]
    fn test_jetstream_source_creation() {
        let config = JetstreamSourceConfig {
            archive_url: "https://api.old-faithful.net".to_string(),
            range: SlotRangeConfig {
                slot_start: Some(1000),
                slot_end: Some(2000),
                epoch: None,
            },
            threads: 4,
            network: "mainnet".to_string(),
            compact_index_base_url: "https://files.old-faithful.net".to_string(),
            network_capacity_mb: 1000,
            sequential: false,
            reverse: false,
            buffer_window_bytes: None,
            stats_interval_slots: 10_000,
            possible_leader_skipped_tx: None,
            shutdown_signal_tx: None,
        };

        let source = JetstreamSource::from_config(config);

        assert_eq!(source.config.archive_url, "https://api.old-faithful.net");
        assert_eq!(source.config.threads, 4);
        assert_eq!(source.config.network, "mainnet");
        assert!(!source.config.sequential);
        assert!(source.config.buffer_window_bytes.is_none());
    }

    #[test]
    fn test_jetstream_source_config_toml_roundtrip() {
        let toml_str = r#"
archive-url = "https://api.old-faithful.net"
threads = 4
network = "mainnet"
compact-index-base-url = "https://files.old-faithful.net"
network-capacity-mb = 1000
sequential = true
reverse = true
buffer-window-bytes = 1073741824
stats-interval-slots = 500

[range]
slot-start = 1000
slot-end = 2000
"#;

        let config: JetstreamSourceConfig =
            toml::from_str(toml_str).expect("valid TOML for JetstreamSourceConfig");

        assert!(config.sequential);
        assert!(config.reverse);
        assert_eq!(config.buffer_window_bytes, Some(1_073_741_824));
        assert_eq!(config.stats_interval_slots, 500);
        assert_eq!(config.archive_url, "https://api.old-faithful.net");
        assert_eq!(config.threads, 4);
    }

    #[test]
    fn test_jetstream_source_config_toml_defaults_when_omitted() {
        let toml_str = r#"
archive-url = "https://api.old-faithful.net"
threads = 4
network = "mainnet"
compact-index-base-url = "https://files.old-faithful.net"
network-capacity-mb = 1000

[range]
slot-start = 1000
slot-end = 2000
"#;

        let config: JetstreamSourceConfig = toml::from_str(toml_str)
            .expect("TOML omitting `sequential` and `buffer-window-bytes` must deserialize");

        assert!(
            !config.sequential,
            "`sequential` must default to false when absent from TOML"
        );
        assert!(
            !config.reverse,
            "`reverse` must default to false when absent from TOML"
        );
        assert!(
            config.buffer_window_bytes.is_none(),
            "`buffer_window_bytes` must default to None when absent from TOML"
        );
        assert_eq!(
            config.stats_interval_slots, 10_000,
            "`stats_interval_slots` must default to 10_000 when absent from TOML"
        );
    }

    /// Sequential runs get a bounded default window, since upstream's RAM-derived
    /// one can't fill inside its 180s timeout; an explicit value always wins.
    #[test]
    fn effective_buffer_window_bytes_table() {
        let default = Some(DEFAULT_SEQUENTIAL_BUFFER_WINDOW_BYTES);
        let huge = DEFAULT_SEQUENTIAL_BUFFER_WINDOW_BYTES * 16;

        for (sequential, reverse, configured, expected) in [
            (false, false, None, None),
            (true, false, None, default),
            (false, true, None, default),
            (true, true, None, default),
            (true, false, Some(huge), Some(huge)),
            (false, true, Some(4096), Some(4096)),
            (false, false, Some(4096), Some(4096)),
        ] {
            assert_eq!(
                effective_buffer_window_bytes(sequential, reverse, configured),
                expected,
                "sequential={sequential} reverse={reverse} configured={configured:?}"
            );
        }
    }

    #[tokio::test]
    async fn possible_leader_skipped_events_use_side_channel() {
        let (updates_tx, mut updates_rx) = mpsc::channel(4);
        let (skipped_tx, mut skipped_rx) = mpsc::channel(4);
        let handler = ShipsternStreamHandler::new(
            updates_tx,
            Some(skipped_tx),
            Filters::new(std::collections::HashMap::new()),
        );

        handler
            .process_block(BlockData::PossibleLeaderSkipped { slot: 123 })
            .await
            .expect("side-channel send should succeed");

        let skipped = skipped_rx.recv().await.expect("skipped event");
        assert_eq!(skipped, PossibleLeaderSkippedEvent { slot: 123 });
        assert!(
            updates_rx.try_recv().is_err(),
            "no fake block update should be emitted"
        );
    }

    #[tokio::test]
    async fn buffered_entries_attach_to_block_when_include_entries_set() {
        use std::collections::HashMap as StdHashMap;

        use shipstern_core::{BlockPrefilter, Prefilter};
        use solana_hash::Hash;
        use solana_runtime::bank::KeyedRewardsAndNumPartitions;

        let mut prefilters = StdHashMap::new();
        prefilters.insert("block-with-entries".to_string(), Prefilter {
            account: None,
            transaction: None,
            block_meta: None,
            block_footer: None,
            block: Some(BlockPrefilter {
                accounts_include: Default::default(),
                include_transactions: false,
                include_accounts: false,
                include_entries: true,
                cuckoo_accounts_include: Default::default(),
            }),
            slot: None,
        });
        let filters = Filters::new(prefilters);

        let (updates_tx, mut updates_rx) = mpsc::channel(4);
        let handler = ShipsternStreamHandler::new(updates_tx, None, filters);
        assert!(handler.wants_entries, "filter requested entries");

        for entry_index in 0..3 {
            handler
                .process_entry(EntryData {
                    slot: 42,
                    entry_index,
                    transaction_indexes: (entry_index * 2)..(entry_index * 2 + 2),
                    num_hashes: 12_500,
                    hash: Hash::new_from_array([entry_index as u8; 32]),
                })
                .await
                .expect("entry buffer push");
        }

        handler
            .process_block(BlockData::Block {
                parent_slot: 41,
                parent_blockhash: Hash::default(),
                slot: 42,
                blockhash: Hash::default(),
                rewards: KeyedRewardsAndNumPartitions {
                    keyed_rewards: Vec::new(),
                    num_partitions: None,
                },
                commission_rate_in_basis_points: false,
                block_time: None,
                block_height: None,
                executed_transaction_count: 6,
                entry_count: 3,
                block_markers: None,
                block_id: None,
            })
            .await
            .expect("block emission");

        let update = updates_rx.recv().await.expect("block update");
        let UpdateOneof::Block(block) = update
            .expect("ok")
            .update_oneof
            .expect("update_oneof present")
        else {
            panic!("expected Block variant");
        };

        assert_eq!(block.entries_count, 3);
        assert_eq!(block.entries.len(), 3);
        assert_eq!(block.entries[0].index, 0);
        assert_eq!(block.entries[0].starting_transaction_index, 0);
        assert_eq!(block.entries[0].executed_transaction_count, 2);
        assert_eq!(block.entries[2].index, 2);
        assert_eq!(block.entries[2].starting_transaction_index, 4);

        // Buffer must be drained after emission — second block on the same slot
        // would otherwise leak stale entries.
        assert!(
            handler
                .entry_buffer
                .lock()
                .expect("entry_buffer poisoned")
                .is_empty(),
            "entry buffer must be drained after block emission"
        );
    }

    #[tokio::test]
    async fn a_closed_receiver_signals_shutdown() {
        use shipstern_core::{BlockMetaPrefilter, Prefilter};

        let filters = filters_with("wants-block-meta", Prefilter {
            block_meta: Some(BlockMetaPrefilter {}),
            ..Prefilter::default()
        });
        let (updates_tx, updates_rx) = mpsc::channel(4);
        let handler = ShipsternStreamHandler::new(updates_tx, None, filters);
        let mut shutdown = handler.shutdown.subscribe();
        drop(updates_rx);

        let result = handler.process_block(sample_block()).await;

        assert!(result.is_err(), "the closed channel fails the callback");
        assert!(
            shutdown.try_recv().is_ok(),
            "the firehose is told to stop, or it retries the callback with no limit"
        );
    }

    /// A dropped side-channel receiver stops the firehose and fails the run.
    #[tokio::test]
    async fn a_closed_side_channel_signals_shutdown() {
        let (updates_tx, _updates_rx) = mpsc::channel(4);
        let (skipped_tx, skipped_rx) = mpsc::channel(1);
        drop(skipped_rx);
        let handler = ShipsternStreamHandler::new(
            updates_tx,
            Some(skipped_tx),
            Filters::new(std::collections::HashMap::new()),
        );
        let mut shutdown = handler.shutdown.subscribe();

        let result = handler
            .process_block(BlockData::PossibleLeaderSkipped { slot: 7 })
            .await;

        assert!(result.is_err(), "the send fails");
        assert!(shutdown.try_recv().is_ok(), "the firehose is told to stop");
        // The firehose returns Ok(()) after a shutdown (jetstreamer-firehose e522a67).
        assert!(
            handler.exit_status::<&str>(Ok(()), 0, 10).is_err(),
            "a cut-short replay must not exit as Completed"
        );
    }

    #[test]
    fn a_closed_receiver_exits_with_receiver_dropped() {
        assert!(matches!(
            exit_status::<&str>(true, false, false, Ok(()), 0, 10),
            Ok(SourceExitStatus::ReceiverDropped)
        ));
        assert!(matches!(
            exit_status::<&str>(false, false, false, Ok(()), 0, 10),
            Ok(SourceExitStatus::Completed)
        ));
        assert!(exit_status(false, false, false, Err(("boom", 7)), 0, 10).is_err());
        assert!(
            matches!(
                exit_status(true, false, false, Err(("boom", 7)), 0, 10),
                Ok(SourceExitStatus::ReceiverDropped)
            ),
            "a closed receiver wins over a firehose error"
        );
        assert!(
            matches!(
                exit_status::<&str>(true, true, false, Ok(()), 0, 10),
                Ok(SourceExitStatus::ReceiverDropped)
            ),
            "a closed receiver wins over a closed side channel"
        );
        assert!(
            matches!(
                exit_status::<&str>(false, false, true, Ok(()), 0, 10),
                Err(Error::EntryBufferPoisoned(_))
            ),
            "a poisoned entry buffer must not exit as Completed"
        );
        assert!(
            matches!(
                exit_status::<&str>(true, false, true, Ok(()), 0, 10),
                Ok(SourceExitStatus::ReceiverDropped)
            ),
            "a closed receiver wins over a poisoned entry buffer"
        );
    }

    #[tokio::test]
    async fn process_entry_returns_error_when_buffer_mutex_poisoned() {
        use std::collections::HashMap as StdHashMap;

        use shipstern_core::{BlockPrefilter, Prefilter};

        let mut prefilters = StdHashMap::new();
        prefilters.insert("wants-entries".to_string(), Prefilter {
            account: None,
            transaction: None,
            block_meta: None,
            block_footer: None,
            block: Some(BlockPrefilter {
                accounts_include: Default::default(),
                include_transactions: false,
                include_accounts: false,
                include_entries: true,
                cuckoo_accounts_include: Default::default(),
            }),
            slot: None,
        });
        let filters = Filters::new(prefilters);

        let (updates_tx, _updates_rx) = mpsc::channel(4);
        let handler = Arc::new(ShipsternStreamHandler::new(updates_tx, None, filters));
        let mut shutdown = handler.shutdown.subscribe();

        // Poison the mutex by panicking while holding the lock on a worker
        // thread. After the join, any subsequent `.lock()` returns Err.
        let poisoner = Arc::clone(&handler);
        let join = std::thread::spawn(move || {
            let _guard = poisoner.entry_buffer.lock().unwrap();
            panic!("intentional poison for test");
        })
        .join();
        assert!(join.is_err(), "poisoner thread should have panicked");

        let result = handler
            .process_entry(EntryData {
                slot: 1,
                entry_index: 0,
                transaction_indexes: 0..0,
                num_hashes: 0,
                hash: solana_hash::Hash::default(),
            })
            .await;

        let err = result.expect_err("poisoned mutex must surface as error, not panic");
        let downcast = err
            .downcast_ref::<Error>()
            .expect("error must downcast to jetstream-source Error");
        assert!(
            matches!(downcast, Error::EntryBufferPoisoned(_)),
            "expected EntryBufferPoisoned, got {downcast:?}"
        );
        assert!(
            shutdown.try_recv().is_ok(),
            "poisoning entry_buffer must signal shutdown so firehose does not retry infinitely"
        );
        assert!(
            matches!(
                handler.exit_status::<&str>(Ok(()), 0, 10),
                Err(Error::EntryBufferPoisoned(_))
            ),
            "poisoned entry_buffer must surface as an error in exit_status"
        );
    }

    #[test]
    fn process_env_config_tracks_and_validates_archive_url() {
        let config = JetstreamSourceConfig {
            archive_url: "https://mirror.example.com".to_string(),
            range: SlotRangeConfig {
                slot_start: Some(100),
                slot_end: Some(200),
                epoch: None,
            },
            threads: 2,
            network: "mainnet".to_string(),
            compact_index_base_url: "https://index.example.com".to_string(),
            network_capacity_mb: 500,
            sequential: false,
            reverse: false,
            buffer_window_bytes: None,
            stats_interval_slots: 0,
            possible_leader_skipped_tx: None,
            shutdown_signal_tx: None,
        };

        let expected = ProcessEnvConfig::from_config(&config);
        assert_eq!(expected.archive_url, "https://mirror.example.com");
        assert!(expected.validate_matches(&expected).is_ok());

        let mut actual = expected.clone();
        actual.archive_url = "https://files.old-faithful.net".to_string();
        let err = expected
            .validate_matches(&actual)
            .expect_err("mismatched archive_url must fail validation");
        assert!(
            matches!(err, Error::EnvMismatch(ref msg) if msg.contains("JETSTREAMER_HTTP_BASE_URL")),
            "expected EnvMismatch mentioning JETSTREAMER_HTTP_BASE_URL, got {err:?}"
        );
    }

    #[test]
    fn epoch_overflow_is_rejected() {
        const SLOTS_PER_EPOCH: u64 = 432_000;

        for epoch in [u64::MAX, u64::MAX / SLOTS_PER_EPOCH] {
            let config = SlotRangeConfig {
                slot_start: None,
                slot_end: None,
                epoch: Some(epoch),
            };
            let err = config
                .to_slot_range()
                .expect_err("overflowing epoch must return InvalidConfig");
            assert!(
                matches!(err, Error::InvalidConfig(_)),
                "expected InvalidConfig for epoch {epoch}, got {err:?}"
            );
        }

        let max_valid_epoch = (u64::MAX / SLOTS_PER_EPOCH) - 1;
        let (start, end) = SlotRangeConfig {
            slot_start: None,
            slot_end: None,
            epoch: Some(max_valid_epoch),
        }
        .to_slot_range()
        .expect("largest non-overflowing epoch must succeed");
        assert_eq!(end - start, SLOTS_PER_EPOCH);
    }

    #[tokio::test]
    async fn replayed_entries_for_the_same_slot_are_deduplicated() {
        use std::collections::HashMap as StdHashMap;

        use shipstern_core::{BlockPrefilter, Prefilter};
        use solana_hash::Hash;

        let mut prefilters = StdHashMap::new();
        prefilters.insert("block-with-entries".to_string(), Prefilter {
            block: Some(BlockPrefilter {
                include_entries: true,
                ..BlockPrefilter::default()
            }),
            ..Prefilter::default()
        });
        let (updates_tx, mut updates_rx) = mpsc::channel(4);
        let handler = ShipsternStreamHandler::new(updates_tx, None, Filters::new(prefilters));

        let make_entry = |entry_index: usize, tag: u8| EntryData {
            slot: 42,
            entry_index,
            transaction_indexes: entry_index..(entry_index + 1),
            num_hashes: 100 + entry_index as u64,
            hash: Hash::new_from_array([tag; 32]),
        };

        // First attempt delivers entries 0 and 1 before retrying the slot.
        handler.process_entry(make_entry(0, 1)).await.unwrap();
        handler.process_entry(make_entry(1, 2)).await.unwrap();

        // Retry replays 0 and 1, then finishes with 2.
        handler.process_entry(make_entry(0, 10)).await.unwrap();
        handler.process_entry(make_entry(1, 11)).await.unwrap();
        handler.process_entry(make_entry(2, 12)).await.unwrap();

        handler.process_block(sample_block()).await.unwrap();

        let update = updates_rx.recv().await.expect("block update").expect("ok");
        let Some(UpdateOneof::Block(block)) = update.update_oneof else {
            panic!("expected Block variant");
        };

        assert_eq!(block.entries.len(), 3);
        assert_eq!(
            block.entries.iter().map(|e| e.index).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(block.entries[0].hash, vec![10u8; 32]);
        assert_eq!(block.entries[1].hash, vec![11u8; 32]);
        assert_eq!(block.entries[2].hash, vec![12u8; 32]);
        assert!(handler.entry_buffer.lock().unwrap().is_empty());
    }

    fn sample_transaction(
        signature_bytes: [u8; 64],
        is_vote: bool,
        failed: bool,
        static_keys: Vec<solana_pubkey::Pubkey>,
        loaded_writable: Vec<solana_pubkey::Pubkey>,
        loaded_readonly: Vec<solana_pubkey::Pubkey>,
    ) -> TransactionData {
        use solana_hash::Hash;
        use solana_message::{
            v0::{self, LoadedAddresses},
            MessageHeader, VersionedMessage,
        };
        use solana_signature::Signature;
        use solana_transaction::{versioned::VersionedTransaction, TransactionError};
        use solana_transaction_status::TransactionStatusMeta;

        let signature = Signature::from(signature_bytes);
        TransactionData {
            slot: 42,
            transaction_slot_index: 0,
            signature,
            message_hash: Hash::default(),
            is_vote,
            transaction_status_meta: TransactionStatusMeta {
                status: if failed {
                    Err(TransactionError::AccountNotFound)
                } else {
                    Ok(())
                },
                loaded_addresses: LoadedAddresses {
                    writable: loaded_writable,
                    readonly: loaded_readonly,
                },
                ..Default::default()
            },
            transaction: VersionedTransaction {
                signatures: vec![signature],
                message: VersionedMessage::V0(v0::Message {
                    header: MessageHeader {
                        num_required_signatures: 1,
                        num_readonly_signed_accounts: 0,
                        num_readonly_unsigned_accounts: 0,
                    },
                    account_keys: static_keys,
                    recent_blockhash: Hash::default(),
                    instructions: vec![],
                    address_table_lookups: vec![],
                }),
            },
        }
    }

    #[tokio::test]
    async fn transaction_prefilter_enforces_failed_flag() {
        use std::collections::HashMap as StdHashMap;

        use shipstern_core::Prefilter;

        let mut prefilters = StdHashMap::new();
        prefilters.insert("ok-only".to_string(), Prefilter {
            transaction: Some(TransactionPrefilter {
                failed: Some(false),
                ..TransactionPrefilter::default()
            }),
            ..Prefilter::default()
        });
        prefilters.insert("failed-only".to_string(), Prefilter {
            transaction: Some(TransactionPrefilter {
                failed: Some(true),
                ..TransactionPrefilter::default()
            }),
            ..Prefilter::default()
        });
        prefilters.insert("any-status".to_string(), Prefilter {
            transaction: Some(TransactionPrefilter {
                failed: None,
                ..TransactionPrefilter::default()
            }),
            ..Prefilter::default()
        });

        let (tx, mut rx) = mpsc::channel(4);
        let handler = ShipsternStreamHandler::new(tx, None, Filters::new(prefilters));

        let ok_tx = sample_transaction([1u8; 64], false, false, vec![], vec![], vec![]);
        let err_tx = sample_transaction([2u8; 64], false, true, vec![], vec![], vec![]);

        handler.process_transaction(ok_tx).await.unwrap();
        let mut ok_filters = rx.recv().await.unwrap().unwrap().filters;
        ok_filters.sort();
        assert_eq!(ok_filters, vec!["any-status", "ok-only"]);

        handler.process_transaction(err_tx.clone()).await.unwrap();
        let mut err_filters = rx.recv().await.unwrap().unwrap().filters;
        err_filters.sort();
        assert_eq!(err_filters, vec!["any-status", "failed-only"]);

        // With only a default (`failed: Some(false)`) filter, a failed tx is dropped completely.
        let (tx_only_ok, mut rx_only_ok) = mpsc::channel(4);
        let ok_handler = ShipsternStreamHandler::new(
            tx_only_ok,
            None,
            filters_with("default-ok", Prefilter {
                transaction: Some(TransactionPrefilter::default()),
                ..Prefilter::default()
            }),
        );
        ok_handler.process_transaction(err_tx).await.unwrap();
        assert!(
            rx_only_ok.try_recv().is_err(),
            "failed tx must not be emitted when only failed=Some(false) filters are active"
        );
    }

    #[tokio::test]
    async fn transaction_prefilter_enforces_vote_signature_and_account_sets() {
        use std::collections::HashSet;

        use shipstern_core::{CuckooAccounts, Prefilter};
        use solana_pubkey::Pubkey as SolanaPubkey;

        let static_key = SolanaPubkey::new_from_array([1u8; 32]);
        let loaded_writable = SolanaPubkey::new_from_array([2u8; 32]);
        let loaded_readonly = SolanaPubkey::new_from_array([3u8; 32]);
        let absent_key = SolanaPubkey::new_from_array([4u8; 32]);

        let to_core = |k: SolanaPubkey| Pubkey::new(k.to_bytes());

        // Leading zero bytes exercise canonical base58 decoding.
        let mut sig_bytes = [7u8; 64];
        sig_bytes[0] = 0;
        sig_bytes[1] = 0;
        let matching_sig = shipstern_core::bs58::encode(&sig_bytes).into_string();
        let other_sig = shipstern_core::bs58::encode([8u8; 64]).into_string();

        let non_vote_tx = sample_transaction(
            sig_bytes,
            false,
            false,
            vec![static_key],
            vec![loaded_writable],
            vec![loaded_readonly],
        );
        let vote_tx = sample_transaction(
            sig_bytes,
            true,
            false,
            vec![static_key],
            vec![loaded_writable],
            vec![loaded_readonly],
        );

        // Vote filter
        let no_votes = TransactionPrefilter {
            vote: Some(false),
            ..TransactionPrefilter::default()
        };
        assert!(transaction_matches(&no_votes, &non_vote_tx));
        assert!(!transaction_matches(&no_votes, &vote_tx));

        let only_votes = TransactionPrefilter {
            vote: Some(true),
            ..TransactionPrefilter::default()
        };
        assert!(!transaction_matches(&only_votes, &non_vote_tx));
        assert!(transaction_matches(&only_votes, &vote_tx));

        // Signature filter
        let sig_match = TransactionPrefilter {
            signature: Some(matching_sig),
            ..TransactionPrefilter::default()
        };
        assert!(transaction_matches(&sig_match, &non_vote_tx));
        for bad_sig in [
            other_sig,
            "not-valid-base58-0OIl".to_string(),
            shipstern_core::bs58::encode([1u8; 32]).into_string(),
        ] {
            let filter = TransactionPrefilter {
                signature: Some(bad_sig),
                ..TransactionPrefilter::default()
            };
            assert!(!transaction_matches(&filter, &non_vote_tx));
        }

        // accounts_include hits static, loaded writable, and loaded readonly keys
        for present in [static_key, loaded_writable, loaded_readonly] {
            let filter = TransactionPrefilter {
                accounts_include: HashSet::from([to_core(present)]),
                ..TransactionPrefilter::default()
            };
            assert!(transaction_matches(&filter, &non_vote_tx));
        }
        let include_miss = TransactionPrefilter {
            accounts_include: HashSet::from([to_core(absent_key)]),
            ..TransactionPrefilter::default()
        };
        assert!(!transaction_matches(&include_miss, &non_vote_tx));

        // cuckoo_accounts_include matches loaded keys and unions with accounts_include
        let cuckoo_hit = TransactionPrefilter {
            accounts_include: HashSet::from([to_core(absent_key)]),
            cuckoo_accounts_include: CuckooAccounts::from_iter([to_core(loaded_writable)]),
            ..TransactionPrefilter::default()
        };
        assert!(transaction_matches(&cuckoo_hit, &non_vote_tx));

        let cuckoo_miss = TransactionPrefilter {
            cuckoo_accounts_include: CuckooAccounts::from_iter([to_core(absent_key)]),
            ..TransactionPrefilter::default()
        };
        assert!(!transaction_matches(&cuckoo_miss, &non_vote_tx));

        // accounts_required requires every key across static + loaded sets
        let required_hit = TransactionPrefilter {
            accounts_required: HashSet::from([to_core(static_key), to_core(loaded_readonly)]),
            ..TransactionPrefilter::default()
        };
        assert!(transaction_matches(&required_hit, &non_vote_tx));

        let required_miss = TransactionPrefilter {
            accounts_required: HashSet::from([to_core(static_key), to_core(absent_key)]),
            ..TransactionPrefilter::default()
        };
        assert!(!transaction_matches(&required_miss, &non_vote_tx));

        // accounts_exclude rejects even when accounts_include matches
        for excluded in [static_key, loaded_writable, loaded_readonly] {
            let filter = TransactionPrefilter {
                accounts_include: HashSet::from([to_core(static_key)]),
                accounts_exclude: HashSet::from([to_core(excluded)]),
                ..TransactionPrefilter::default()
            };
            assert!(!transaction_matches(&filter, &non_vote_tx));
        }
        let exclude_absent = TransactionPrefilter {
            accounts_include: HashSet::from([to_core(static_key)]),
            accounts_exclude: HashSet::from([to_core(absent_key)]),
            ..TransactionPrefilter::default()
        };
        assert!(transaction_matches(&exclude_absent, &non_vote_tx));

        // End-to-end through process_transaction: only matching filter IDs are emitted
        let (tx, mut rx) = mpsc::channel(4);
        let handler = ShipsternStreamHandler::new(
            tx,
            None,
            filters_with("loaded-readonly-hit", Prefilter {
                transaction: Some(TransactionPrefilter {
                    accounts_include: HashSet::from([to_core(loaded_readonly)]),
                    ..TransactionPrefilter::default()
                }),
                ..Prefilter::default()
            }),
        );
        handler.process_transaction(non_vote_tx).await.unwrap();
        let update = rx.recv().await.unwrap().unwrap();
        assert_eq!(update.filters, vec!["loaded-readonly-hit".to_string()]);
    }

    #[test]
    fn firehose_callbacks_are_enabled_only_for_active_consumers() {
        use shipstern_core::{BlockMetaPrefilter, Prefilter};

        let (tx, _rx) = mpsc::channel(1);
        let empty = ShipsternStreamHandler::new(tx.clone(), None, Filters::new(HashMap::new()));
        assert!(!empty.wants_blocks());
        assert!(!empty.wants_transactions());

        let (skipped_tx, _skipped_rx) = mpsc::channel(1);
        let skipped_only =
            ShipsternStreamHandler::new(tx.clone(), Some(skipped_tx), Filters::new(HashMap::new()));
        assert!(skipped_only.wants_blocks());
        assert!(!skipped_only.wants_transactions());

        let tx_only = ShipsternStreamHandler::new(
            tx.clone(),
            None,
            filters_with("tx", Prefilter {
                transaction: Some(TransactionPrefilter::default()),
                ..Prefilter::default()
            }),
        );
        assert!(!tx_only.wants_blocks());
        assert!(tx_only.wants_transactions());

        let block_meta_only = ShipsternStreamHandler::new(
            tx,
            None,
            filters_with("meta", Prefilter {
                block_meta: Some(BlockMetaPrefilter {}),
                ..Prefilter::default()
            }),
        );
        assert!(block_meta_only.wants_blocks());
        assert!(!block_meta_only.wants_transactions());
    }

    #[tokio::test]
    async fn blocked_sends_abort_promptly_on_shutdown() {
        use std::time::Duration;

        use shipstern_core::{BlockMetaPrefilter, Prefilter};

        // 1. Main updates channel full while receiver is still alive.
        let (updates_tx, _updates_rx) = mpsc::channel(1);
        updates_tx
            .send(Ok(SubscribeUpdate::default()))
            .await
            .expect("fill updates channel");

        let handler = Arc::new(ShipsternStreamHandler::new(
            updates_tx,
            None,
            filters_with("meta", Prefilter {
                block_meta: Some(BlockMetaPrefilter {}),
                ..Prefilter::default()
            }),
        ));

        let send_task = {
            let handler = Arc::clone(&handler);
            tokio::spawn(async move { handler.process_block(sample_block()).await })
        };
        tokio::task::yield_now().await;
        handler.signal_shutdown();

        let res = tokio::time::timeout(Duration::from_secs(1), send_task)
            .await
            .expect("blocked updates send must not deadlock on shutdown")
            .expect("task should not panic");
        assert!(
            res.is_err(),
            "aborted updates send must return an error to stop firehose"
        );

        // 2. Side channel full while receiver is still alive.
        let (updates_tx, _updates_rx) = mpsc::channel(1);
        let (skipped_tx, _skipped_rx) = mpsc::channel(1);
        skipped_tx
            .send(PossibleLeaderSkippedEvent { slot: 1 })
            .await
            .expect("fill skipped_slots channel");

        let side_handler = Arc::new(ShipsternStreamHandler::new(
            updates_tx,
            Some(skipped_tx),
            Filters::new(HashMap::new()),
        ));

        let side_task = {
            let handler = Arc::clone(&side_handler);
            tokio::spawn(async move {
                handler
                    .process_block(BlockData::PossibleLeaderSkipped { slot: 2 })
                    .await
            })
        };
        tokio::task::yield_now().await;
        side_handler.signal_shutdown();

        let side_res = tokio::time::timeout(Duration::from_secs(1), side_task)
            .await
            .expect("blocked skipped_slots send must not deadlock on shutdown")
            .expect("task should not panic");
        assert!(
            side_res.is_err(),
            "aborted side-channel send must return an error to stop firehose"
        );
        assert!(
            !side_handler.side_channel_closed.load(Ordering::Relaxed),
            "shutdown must not misclassify a full side channel as closed"
        );
    }

    /// Build a `Filters` set holding a single prefilter under `filter_id`.
    fn filters_with(filter_id: &str, prefilter: shipstern_core::Prefilter) -> Filters {
        let mut prefilters = std::collections::HashMap::new();
        prefilters.insert(filter_id.to_string(), prefilter);

        Filters::new(prefilters)
    }

    /// A block covering every slot-scoped variant, so one call can prove which
    /// updates a given prefilter does and does not produce.
    fn sample_block() -> BlockData {
        use solana_hash::Hash;
        use solana_runtime::bank::KeyedRewardsAndNumPartitions;

        BlockData::Block {
            parent_slot: 41,
            parent_blockhash: Hash::default(),
            slot: 42,
            blockhash: Hash::default(),
            rewards: KeyedRewardsAndNumPartitions {
                keyed_rewards: Vec::new(),
                num_partitions: None,
            },
            commission_rate_in_basis_points: false,
            block_time: Some(1_700_000_000),
            block_height: Some(7),
            executed_transaction_count: 6,
            entry_count: 3,
            block_markers: None,
            block_id: None,
        }
    }

    /// The runtime dispatches by `UpdateOneof` variant, so a `block_meta`
    /// prefilter must get an actual `BlockMeta` update. Riding along on a
    /// `Block` update would match no pipeline and be dropped.
    #[tokio::test]
    async fn block_meta_prefilter_receives_a_block_meta_update() {
        use shipstern_core::{BlockMetaPrefilter, Prefilter};

        let filters = filters_with("wants-block-meta", Prefilter {
            account: None,
            transaction: None,
            block_meta: Some(BlockMetaPrefilter {}),
            block_footer: None,
            block: None,
            slot: None,
        });

        let (updates_tx, mut updates_rx) = mpsc::channel(4);
        let handler = ShipsternStreamHandler::new(updates_tx, None, filters);

        assert!(
            handler.block_matches.is_empty(),
            "a block-meta prefilter must not be bucketed as a block filter"
        );

        handler
            .process_block(sample_block())
            .await
            .expect("block emission");

        let update = updates_rx.recv().await.expect("update").expect("ok");
        assert_eq!(update.filters, vec!["wants-block-meta".to_string()]);

        let Some(UpdateOneof::BlockMeta(meta)) = update.update_oneof else {
            panic!("expected BlockMeta variant, got {:?}", update.update_oneof);
        };

        assert_eq!(meta.slot, 42);
        assert_eq!(meta.parent_slot, 41);
        assert_eq!(meta.executed_transaction_count, 6);
        assert_eq!(meta.entries_count, 3);
        assert_eq!(meta.block_time.map(|t| t.timestamp), Some(1_700_000_000));
        assert_eq!(meta.block_height.map(|h| h.block_height), Some(7));
        assert!(meta.rewards.is_some(), "rewards must be forwarded");

        assert!(
            updates_rx.try_recv().is_err(),
            "no Block update should be emitted for a block-meta-only filter"
        );
    }

    /// Archived history is finalized, so a replayed slot reports exactly one
    /// status transition rather than the live processed/confirmed sequence.
    #[tokio::test]
    async fn slot_prefilter_receives_a_finalized_slot_update() {
        use shipstern_core::{Prefilter, SlotPrefilter};

        let filters = filters_with("wants-slots", Prefilter {
            account: None,
            transaction: None,
            block_meta: None,
            block_footer: None,
            block: None,
            slot: Some(SlotPrefilter::default()),
        });

        let (updates_tx, mut updates_rx) = mpsc::channel(4);
        let handler = ShipsternStreamHandler::new(updates_tx, None, filters);

        assert!(
            handler.block_matches.is_empty(),
            "a slot prefilter must not be bucketed as a block filter"
        );

        handler
            .process_block(sample_block())
            .await
            .expect("block emission");

        let update = updates_rx.recv().await.expect("update").expect("ok");
        assert_eq!(update.filters, vec!["wants-slots".to_string()]);

        let Some(UpdateOneof::Slot(slot_update)) = update.update_oneof else {
            panic!("expected Slot variant, got {:?}", update.update_oneof);
        };

        assert_eq!(slot_update.slot, 42);
        assert_eq!(slot_update.parent, Some(41));
        assert_eq!(slot_update.status, SlotStatus::SlotFinalized as i32);
        assert_eq!(slot_update.dead_error, None);

        assert!(
            updates_rx.try_recv().is_err(),
            "no Block update should be emitted for a slot-only filter"
        );
    }

    /// One parser asking for all three variants must get all three, each
    /// addressed to its own filter ID.
    #[tokio::test]
    async fn every_requested_variant_is_emitted_for_one_block() {
        use shipstern_core::{BlockMetaPrefilter, BlockPrefilter, Prefilter, SlotPrefilter};

        let filters = filters_with("wants-everything", Prefilter {
            account: None,
            transaction: None,
            block_meta: Some(BlockMetaPrefilter {}),
            block_footer: None,
            block: Some(BlockPrefilter {
                accounts_include: Default::default(),
                include_transactions: true,
                include_accounts: false,
                include_entries: false,
                cuckoo_accounts_include: Default::default(),
            }),
            slot: Some(SlotPrefilter::default()),
        });

        let (updates_tx, mut updates_rx) = mpsc::channel(8);
        let handler = ShipsternStreamHandler::new(updates_tx, None, filters);

        handler
            .process_block(sample_block())
            .await
            .expect("block emission");

        let mut variants = Vec::new();
        while let Ok(update) = updates_rx.try_recv() {
            let update = update.expect("ok");
            assert_eq!(update.filters, vec!["wants-everything".to_string()]);
            variants.push(match update.update_oneof {
                Some(UpdateOneof::Block(_)) => "block",
                Some(UpdateOneof::BlockMeta(_)) => "block_meta",
                Some(UpdateOneof::Slot(_)) => "slot",
                other => panic!("unexpected variant {other:?}"),
            });
        }

        assert_eq!(variants, ["block", "block_meta", "slot"]);
    }

    #[tokio::test]
    async fn entries_are_not_buffered_when_no_filter_requests_them() {
        let (updates_tx, _updates_rx) = mpsc::channel(4);
        let handler = ShipsternStreamHandler::new(
            updates_tx,
            None,
            Filters::new(std::collections::HashMap::new()),
        );
        assert!(
            !handler.wants_entries,
            "no filter set => entries should be skipped"
        );

        handler
            .process_entry(EntryData {
                slot: 1,
                entry_index: 0,
                transaction_indexes: 0..0,
                num_hashes: 0,
                hash: solana_hash::Hash::default(),
            })
            .await
            .expect("noop entry");

        assert!(
            handler
                .entry_buffer
                .lock()
                .expect("entry_buffer poisoned")
                .is_empty(),
            "buffer must stay empty when wants_entries is false"
        );
    }

    #[test]
    fn test_multiple_epochs() {
        for epoch in [800, 801, 802] {
            let config = SlotRangeConfig {
                slot_start: None,
                slot_end: None,
                epoch: Some(epoch),
            };
            let (start, end_exclusive) = config.to_slot_range().unwrap();
            assert_eq!(start, epoch * 432_000);
            assert_eq!(end_exclusive, (epoch + 1) * 432_000); // end-exclusive
        }
    }

    #[test]
    fn keyed_rewards_round_trip_through_proto() {
        use solana_accounts_db::stake_rewards::StakeRewardInfo;
        use solana_pubkey::Pubkey;
        use solana_reward_info::RewardType as SdkRewardType;
        use solana_runtime::bank::KeyedRewardsAndNumPartitions;
        use yellowstone_grpc_proto::solana::storage::confirmed_block as proto;

        let fee_pk = Pubkey::new_unique();
        let rent_pk = Pubkey::new_unique();
        let staking_pk = Pubkey::new_unique();
        let voting_pk = Pubkey::new_unique();
        let odd_pk = Pubkey::new_unique();

        // `solana_runtime::reward_info::RewardInfo` sits behind a private module,
        // so the fixtures are built as `StakeRewardInfo` and converted through
        // the public `From` impl.
        let input = KeyedRewardsAndNumPartitions {
            keyed_rewards: vec![
                (
                    fee_pk,
                    StakeRewardInfo {
                        reward_type: SdkRewardType::Fee,
                        lamports: 1,
                        post_balance: 100,
                        commission_bps: None,
                    }
                    .into(),
                ),
                (
                    rent_pk,
                    StakeRewardInfo {
                        reward_type: SdkRewardType::Rent,
                        lamports: -2, // i64, can be negative
                        post_balance: 200,
                        commission_bps: None,
                    }
                    .into(),
                ),
                (
                    staking_pk,
                    StakeRewardInfo {
                        reward_type: SdkRewardType::Staking,
                        lamports: 3,
                        post_balance: 300,
                        commission_bps: Some(700),
                    }
                    .into(),
                ),
                (
                    voting_pk,
                    StakeRewardInfo {
                        reward_type: SdkRewardType::Voting,
                        lamports: 4,
                        post_balance: 400,
                        commission_bps: Some(0),
                    }
                    .into(),
                ),
                (
                    odd_pk,
                    StakeRewardInfo {
                        reward_type: SdkRewardType::Voting,
                        lamports: 5,
                        post_balance: 500,
                        commission_bps: Some(1234),
                    }
                    .into(),
                ),
            ],
            num_partitions: Some(64),
        };

        let out = convert::keyed_rewards(&input);

        assert_eq!(out.rewards.len(), 5);

        // Pubkey strings round-trip via Display
        assert_eq!(out.rewards[0].pubkey, fee_pk.to_string());
        assert_eq!(out.rewards[1].pubkey, rent_pk.to_string());
        assert_eq!(out.rewards[2].pubkey, staking_pk.to_string());
        assert_eq!(out.rewards[3].pubkey, voting_pk.to_string());

        // Proto enum discriminants: Unspecified=0, Fee=1, Rent=2, Staking=3, Voting=4.
        assert_eq!(out.rewards[0].reward_type, proto::RewardType::Fee as i32);
        assert_eq!(out.rewards[1].reward_type, proto::RewardType::Rent as i32);
        assert_eq!(
            out.rewards[2].reward_type,
            proto::RewardType::Staking as i32
        );
        assert_eq!(out.rewards[3].reward_type, proto::RewardType::Voting as i32);

        // Lamports + post_balance pass through unchanged.
        assert_eq!(out.rewards[1].lamports, -2);
        assert_eq!(out.rewards[2].post_balance, 300);

        // Basis points come straight from the source, empty when absent.
        assert_eq!(out.rewards[0].commission_bps, "");
        assert_eq!(out.rewards[2].commission_bps, "700");
        assert_eq!(out.rewards[3].commission_bps, "0");

        // Percent is back-derived, and only when the bps divide evenly.
        assert_eq!(out.rewards[0].commission, "");
        assert_eq!(out.rewards[2].commission, "7");
        assert_eq!(out.rewards[3].commission, "0");

        // 1234 bps has no exact percent: bps survive untouched, percent stays empty.
        assert_eq!(out.rewards[4].commission_bps, "1234");
        assert_eq!(out.rewards[4].commission, "");

        // num_partitions wrapped in proto NumPartitions.
        assert_eq!(
            out.num_partitions,
            Some(proto::NumPartitions { num_partitions: 64 })
        );
    }

    /// The second reward conversion path. `transaction_status_meta` carries its
    /// own `proto::Reward` mapping, so `commission_bps` has to be pinned here
    /// too rather than relying on `keyed_rewards` coverage alone.
    #[test]
    fn transaction_status_meta_rewards_carry_commission_bps() {
        use solana_transaction_status::{Reward, RewardType, TransactionStatusMeta};

        let meta = TransactionStatusMeta {
            rewards: Some(vec![
                Reward {
                    pubkey: "voter".to_string(),
                    lamports: 5,
                    post_balance: 50,
                    reward_type: Some(RewardType::Voting),
                    commission: Some(7),
                    commission_bps: Some(700),
                },
                Reward {
                    pubkey: "fee-payer".to_string(),
                    lamports: -1,
                    post_balance: 10,
                    reward_type: Some(RewardType::Fee),
                    commission: None,
                    commission_bps: None,
                },
            ]),
            ..Default::default()
        };

        let out = convert::transaction_status_meta(meta);

        assert_eq!(out.rewards.len(), 2);
        assert_eq!(out.rewards[0].commission, "7");
        assert_eq!(out.rewards[0].commission_bps, "700");
        assert_eq!(out.rewards[1].commission, "");
        assert_eq!(out.rewards[1].commission_bps, "");
    }

    /// `TransactionError` reaches the wire as opaque bytes, so nothing in the
    /// type system says which serializer wrote them. Agave's own
    /// `solana-storage-proto` fills this exact proto field with
    /// `wincode::serialize` as of 4.2 (it was bincode in 3.x), and a consumer
    /// decoding with the 4.x reader has to get the error back intact.
    #[test]
    fn transaction_status_meta_error_bytes_round_trip() {
        use solana_transaction::{InstructionError, TransactionError};
        use solana_transaction_status::TransactionStatusMeta;

        let err = TransactionError::InstructionError(3, InstructionError::Custom(6001));

        let meta = TransactionStatusMeta {
            status: Err(err.clone()),
            ..Default::default()
        };

        let out = convert::transaction_status_meta(meta);

        let bytes = out.err.expect("a failed transaction carries an error").err;
        let decoded: TransactionError = wincode::deserialize(&bytes).expect("wincode decode");

        assert_eq!(decoded, err);
    }

    /// `DeactivatedStake` (Agave 4.2) and `VATDebit` (Agave 4.3) carry negative lamports. A wildcard
    /// arm once mapped `DeactivatedStake` to `Unspecified` and lost the type.
    #[test]
    fn newer_reward_types_survive_both_conversions() {
        use solana_accounts_db::stake_rewards::StakeRewardInfo;
        use solana_pubkey::Pubkey;
        use solana_reward_info::RewardType;
        use solana_runtime::bank::KeyedRewardsAndNumPartitions;
        use solana_transaction_status::{Reward, TransactionStatusMeta};
        use yellowstone_grpc_proto::solana::storage::confirmed_block as proto;

        for (reward_type, lamports, expected) in [
            (
                RewardType::DeactivatedStake,
                -5,
                proto::RewardType::DeactivatedStake,
            ),
            (
                RewardType::VATDebit,
                -800_000_000,
                proto::RewardType::VatDebit,
            ),
        ] {
            let keyed = convert::keyed_rewards(&KeyedRewardsAndNumPartitions {
                keyed_rewards: vec![(
                    Pubkey::new_unique(),
                    StakeRewardInfo {
                        reward_type,
                        lamports,
                        post_balance: 0,
                        commission_bps: None,
                    }
                    .into(),
                )],
                num_partitions: None,
            });
            assert_eq!(
                keyed.rewards[0].reward_type, expected as i32,
                "{reward_type:?}"
            );
            assert_eq!(keyed.rewards[0].lamports, lamports, "{reward_type:?}");

            let meta = convert::transaction_status_meta(TransactionStatusMeta {
                rewards: Some(vec![Reward {
                    pubkey: "staker".to_string(),
                    lamports,
                    post_balance: 0,
                    reward_type: Some(reward_type),
                    commission: None,
                    commission_bps: None,
                }]),
                ..Default::default()
            });
            assert_eq!(
                meta.rewards[0].reward_type, expected as i32,
                "{reward_type:?}"
            );
            assert_eq!(meta.rewards[0].lamports, lamports, "{reward_type:?}");
        }
    }

    mod transaction_versions {
        use solana_hash::Hash;
        use solana_message::{
            compiled_instruction::CompiledInstruction,
            legacy,
            v0::{self, MessageAddressTableLookup},
            v1::{self, TransactionConfig},
            MessageHeader, VersionedMessage,
        };
        use solana_pubkey::Pubkey;
        use solana_signature::Signature;
        use solana_transaction::versioned::VersionedTransaction;

        use crate::convert;

        fn header() -> MessageHeader {
            MessageHeader {
                num_required_signatures: 1,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 1,
            }
        }

        fn instructions() -> Vec<CompiledInstruction> {
            vec![CompiledInstruction {
                program_id_index: 2,
                accounts: vec![0, 1],
                data: vec![7, 7, 7],
            }]
        }

        fn signed(message: VersionedMessage) -> VersionedTransaction {
            VersionedTransaction {
                signatures: vec![Signature::from([3u8; 64])],
                message,
            }
        }

        fn v1_message(config: TransactionConfig) -> VersionedMessage {
            VersionedMessage::V1(v1::Message {
                header: header(),
                config,
                lifetime_specifier: Hash::new_from_array([9u8; 32]),
                account_keys: vec![
                    Pubkey::new_unique(),
                    Pubkey::new_unique(),
                    Pubkey::new_unique(),
                ],
                instructions: instructions(),
            })
        }

        #[test]
        fn legacy_is_unversioned_and_carries_no_config() {
            let blockhash = Hash::new_from_array([1u8; 32]);
            let out = convert::transaction(signed(VersionedMessage::Legacy(legacy::Message {
                header: header(),
                account_keys: vec![Pubkey::new_unique(), Pubkey::new_unique()],
                recent_blockhash: blockhash,
                instructions: instructions(),
            })));

            let msg = out.message.expect("message");
            assert!(!msg.versioned);
            assert!(msg.config.is_none(), "legacy must never gain a config");
            assert!(msg.address_table_lookups.is_empty());
            assert_eq!(msg.recent_blockhash, blockhash.as_ref().to_vec());
        }

        #[test]
        fn v0_keeps_lookups_and_carries_no_config() {
            let lookup_key = Pubkey::new_unique();
            let out = convert::transaction(signed(VersionedMessage::V0(v0::Message {
                header: header(),
                account_keys: vec![Pubkey::new_unique(), Pubkey::new_unique()],
                recent_blockhash: Hash::new_from_array([2u8; 32]),
                instructions: instructions(),
                address_table_lookups: vec![MessageAddressTableLookup {
                    account_key: lookup_key,
                    writable_indexes: vec![4, 5],
                    readonly_indexes: vec![6],
                }],
            })));

            let msg = out.message.expect("message");
            assert!(msg.versioned);
            assert!(
                msg.config.is_none(),
                "a config on V0 would make it read as V1 downstream"
            );
            assert_eq!(msg.address_table_lookups.len(), 1);
            assert_eq!(
                msg.address_table_lookups[0].account_key,
                lookup_key.as_ref().to_vec()
            );
            assert_eq!(msg.address_table_lookups[0].writable_indexes, vec![4, 5]);
            assert_eq!(msg.address_table_lookups[0].readonly_indexes, vec![6]);
        }

        #[test]
        fn v1_preserves_every_config_field_and_drops_no_message_data() {
            let message = v1_message(
                TransactionConfig::empty()
                    .with_priority_fee(5_000)
                    .with_compute_unit_limit(200_000)
                    .with_loaded_accounts_data_size_limit(65_536)
                    .with_heap_size(262_144),
            );
            let VersionedMessage::V1(ref original) = message else {
                unreachable!("constructed as V1")
            };
            let expected_keys: Vec<Vec<u8>> = original
                .account_keys
                .iter()
                .map(|k| k.as_ref().to_vec())
                .collect();
            let expected_lifetime = original.lifetime_specifier.as_ref().to_vec();

            let out = convert::transaction(signed(message.clone()));

            let msg = out.message.expect("message");
            assert!(msg.versioned);
            assert!(
                msg.address_table_lookups.is_empty(),
                "V1 has no address lookup tables"
            );

            let config = msg.config.expect("V1 config must be present");
            assert_eq!(config.priority_fee, Some(5_000));
            assert_eq!(config.compute_unit_limit, Some(200_000));
            assert_eq!(config.loaded_accounts_data_size_limit, Some(65_536));
            assert_eq!(config.heap_size, Some(262_144));

            assert_eq!(msg.account_keys, expected_keys);
            assert_eq!(msg.recent_blockhash, expected_lifetime);
            assert_eq!(msg.instructions.len(), 1);
            assert_eq!(msg.instructions[0].program_id_index, 2);
            assert_eq!(msg.instructions[0].accounts, vec![0, 1]);
            assert_eq!(msg.instructions[0].data, vec![7, 7, 7]);

            let hdr = msg.header.expect("header");
            assert_eq!(hdr.num_required_signatures, 1);
            assert_eq!(hdr.num_readonly_unsigned_accounts, 1);

            assert_eq!(out.signatures, vec![vec![3u8; 64]]);
        }

        /// The proto marks a message as V1 by the *presence* of `config`, not by
        /// its contents. A V1 message that sets no budget fields still has to
        /// arrive as `Some(..)`; collapsing it to `None` is the silent V1 -> V0
        /// downgrade this whole change exists to prevent.
        #[test]
        fn v1_with_an_empty_config_is_still_v1() {
            let out = convert::transaction(signed(v1_message(TransactionConfig::empty())));

            let msg = out.message.expect("message");
            let config = msg
                .config
                .expect("an empty V1 config must still be present");

            assert_eq!(config.priority_fee, None);
            assert_eq!(config.compute_unit_limit, None);
            assert_eq!(config.loaded_accounts_data_size_limit, None);
            assert_eq!(config.heap_size, None);

            // `versioned` alone cannot tell V1 from V0, so it is never the
            // discriminator: both are true here.
            assert!(msg.versioned);
        }

        /// An explicit zero and an unset field encode differently: the config
        /// mask carries a bit per field, so folding `Some(0)` into `None` drops
        /// a bit the sender set and the message no longer round-trips.
        #[test]
        fn v1_zero_valued_config_fields_stay_present() {
            let out = convert::transaction(signed(v1_message(
                TransactionConfig::empty()
                    .with_priority_fee(0)
                    .with_compute_unit_limit(0)
                    .with_loaded_accounts_data_size_limit(0),
            )));

            let config = out
                .message
                .expect("message")
                .config
                .expect("config present");

            assert_eq!(config.priority_fee, Some(0));
            assert_eq!(config.compute_unit_limit, Some(0));
            assert_eq!(config.loaded_accounts_data_size_limit, Some(0));
            // Left unset by the builder, so it stays absent.
            assert_eq!(config.heap_size, None);
        }

        /// Build a V1 transaction whose wire encoding is exactly `target` bytes
        /// by padding the single instruction's data.
        fn v1_transaction_of_wire_size(target: usize) -> VersionedTransaction {
            let mut tx = signed(v1_message(
                TransactionConfig::empty()
                    .with_priority_fee(1)
                    .with_compute_unit_limit(2),
            ));

            let base = wincode::serialize(&tx).expect("serialize").len();
            let pad = target
                .checked_sub(base)
                .expect("target smaller than the empty-payload encoding");

            let VersionedMessage::V1(ref mut msg) = tx.message else {
                unreachable!("constructed as V1")
            };
            msg.instructions[0]
                .data
                .extend(std::iter::repeat_n(0xab, pad));

            let encoded = wincode::serialize(&tx).expect("serialize");
            assert_eq!(encoded.len(), target, "helper must hit the size exactly");

            tx
        }

        /// The decoder boundary Jetstreamer crosses: wire bytes through the same
        /// `wincode::deserialize` call `Transaction::as_parsed` makes, then into
        /// [`convert::transaction`]. The bytes are built locally with the real schema.
        #[test]
        fn v1_wire_bytes_survive_the_firehose_decode_path() {
            let original = signed(v1_message(
                TransactionConfig::empty()
                    .with_priority_fee(12_345)
                    .with_compute_unit_limit(1_400_000)
                    .with_loaded_accounts_data_size_limit(131_072)
                    .with_heap_size(65_536),
            ));

            let wire = wincode::serialize(&original).expect("serialize");

            // V1 inverts the Legacy/V0 layout: the message comes first, and the
            // signatures are appended as a fixed-length array with no ShortU16
            // count, since the header already says how many there are.
            assert_eq!(
                wire[0],
                solana_message::v1::V1_PREFIX,
                "V1 wire bytes start with the 0x81 prefix, not a signature count"
            );
            let sig_bytes = original.signatures.len() * 64;
            assert_eq!(
                &wire[wire.len() - sig_bytes..],
                original.signatures[0].as_ref(),
                "signatures are the trailing bytes of a V1 transaction"
            );

            // The exact call jetstreamer-firehose makes on archive bytes.
            let decoded: VersionedTransaction =
                wincode::deserialize(&wire).expect("wire bytes must decode");

            // The failure this guards against is a decoder that reads the
            // versioned bit, ignores the version number and yields V0.
            let VersionedMessage::V1(ref decoded_msg) = decoded.message else {
                panic!("V1 wire bytes decoded as {:?}", decoded.message)
            };
            assert_eq!(decoded_msg.config.priority_fee, Some(12_345));

            let out = convert::transaction(decoded.clone());
            let msg = out.message.expect("message");
            let config = msg.config.expect("config must survive the decode path");
            assert_eq!(config.priority_fee, Some(12_345));
            assert_eq!(config.compute_unit_limit, Some(1_400_000));
            assert_eq!(config.loaded_accounts_data_size_limit, Some(131_072));
            assert_eq!(config.heap_size, Some(65_536));
            assert!(msg.versioned);
            assert!(msg.address_table_lookups.is_empty());

            // Message bytes and signatures both reconstruct exactly.
            assert_eq!(
                decoded.message.serialize(),
                original.message.serialize(),
                "reconstructed message bytes differ from the original"
            );
            assert_eq!(decoded.signatures, original.signatures);
            assert_eq!(
                out.signatures,
                original
                    .signatures
                    .iter()
                    .map(|s| s.as_ref().to_vec())
                    .collect::<Vec<_>>()
            );
            assert_eq!(wincode::serialize(&decoded).expect("serialize"), wire);
        }

        /// Feeds the real conversion output straight into core, proving the proto this
        /// crate emits is one [`InstructionUpdate::build_from_txn`] can read.
        #[test]
        fn v1_config_survives_from_conversion_into_instruction_shared() {
            use shipstern_core::{instruction::InstructionUpdate, TransactionUpdate};
            use yellowstone_grpc_proto::{
                geyser::SubscribeUpdateTransactionInfo, solana::storage::confirmed_block as proto,
            };

            for (label, config) in [
                (
                    "populated",
                    TransactionConfig::empty()
                        .with_priority_fee(4_242)
                        .with_compute_unit_limit(300_000)
                        .with_loaded_accounts_data_size_limit(98_304)
                        .with_heap_size(131_072),
                ),
                ("empty", TransactionConfig::empty()),
            ] {
                let wire = wincode::serialize(&signed(v1_message(config))).expect("serialize");
                let decoded: VersionedTransaction = wincode::deserialize(&wire).expect("decode");

                // The exact proto message this crate hands the runtime.
                let converted = convert::transaction(decoded);

                let txn = TransactionUpdate {
                    slot: 1,
                    bank_id: 0,
                    transaction: Some(SubscribeUpdateTransactionInfo {
                        signature: vec![3u8; 64],
                        is_vote: false,
                        transaction: Some(converted),
                        meta: Some(proto::TransactionStatusMeta {
                            inner_instructions_none: true,
                            log_messages_none: true,
                            return_data_none: true,
                            ..Default::default()
                        }),
                        index: 0,
                    }),
                };

                let instructions = InstructionUpdate::build_from_txn(&txn)
                    .unwrap_or_else(|e| panic!("{label} v1 should build: {e:?}"));

                assert!(!instructions.is_empty(), "{label}: no instructions built");

                let got = instructions[0]
                    .shared
                    .transaction_config
                    .as_ref()
                    .unwrap_or_else(|| panic!("{label}: config lost between conversion and core"));

                assert_eq!(
                    got.priority_fee, config.priority_fee,
                    "{label} priority_fee"
                );
                assert_eq!(
                    got.compute_unit_limit, config.compute_unit_limit,
                    "{label} compute_unit_limit"
                );
                assert_eq!(
                    got.loaded_accounts_data_size_limit, config.loaded_accounts_data_size_limit,
                    "{label} loaded_accounts_data_size_limit"
                );
                assert_eq!(got.heap_size, config.heap_size, "{label} heap_size");
            }
        }

        /// V0 must arrive at core with no config at all, or a consumer keying
        /// on presence would read it as V1.
        #[test]
        fn v0_reaches_instruction_shared_without_a_config() {
            use shipstern_core::{instruction::InstructionUpdate, TransactionUpdate};
            use yellowstone_grpc_proto::{
                geyser::SubscribeUpdateTransactionInfo, solana::storage::confirmed_block as proto,
            };

            // Three keys, because `instructions()` uses program_id_index 2 and
            // core resolves account indices while building.
            let converted = convert::transaction(signed(VersionedMessage::V0(v0::Message {
                header: header(),
                account_keys: vec![
                    Pubkey::new_unique(),
                    Pubkey::new_unique(),
                    Pubkey::new_unique(),
                ],
                recent_blockhash: Hash::new_from_array([2u8; 32]),
                instructions: instructions(),
                address_table_lookups: vec![],
            })));

            let txn = TransactionUpdate {
                slot: 1,
                bank_id: 0,
                transaction: Some(SubscribeUpdateTransactionInfo {
                    signature: vec![3u8; 64],
                    is_vote: false,
                    transaction: Some(converted),
                    meta: Some(proto::TransactionStatusMeta {
                        inner_instructions_none: true,
                        log_messages_none: true,
                        return_data_none: true,
                        ..Default::default()
                    }),
                    index: 0,
                }),
            };

            let instructions = InstructionUpdate::build_from_txn(&txn).expect("v0 should build");

            assert!(instructions[0].shared.transaction_config.is_none());
        }

        /// Upstream states in `solana-transaction`'s own tests that "v1
        /// transaction format is not compatible with bincode". Pinning that
        /// here stops anyone from later rewriting the round-trip above in terms
        /// of bincode and believing it still proves wire compatibility.
        #[test]
        fn bincode_does_not_produce_v1_wire_bytes() {
            let tx = signed(v1_message(
                TransactionConfig::empty().with_priority_fee(9_000),
            ));

            let wire = wincode::serialize(&tx).expect("wincode");
            let bincoded = bincode::serialize(&tx).expect("bincode");

            assert_ne!(
                wire, bincoded,
                "if these ever match, the bincode caveat is gone and this test should be \
                 revisited rather than deleted"
            );
        }

        /// Legacy and V0 transactions captured from mainnet-beta, decoded and
        /// converted here so the two paths that must not change are pinned
        /// against real traffic rather than only hand-built messages.
        ///
        /// The fixture holds nothing but transaction bytes and the slot and
        /// signature they came from. Nothing here talks to a network.
        #[test]
        fn live_mainnet_legacy_and_v0_convert_unchanged() {
            use base64::{engine::general_purpose::STANDARD, Engine as _};

            let raw = include_str!("../tests/fixtures/mainnet_transactions.json");
            let fixtures: serde_json::Value = serde_json::from_str(raw).expect("fixture json");

            let decode = |name: &str| -> (VersionedTransaction, Vec<u8>) {
                let b64 = fixtures[name]["transaction_base64"]
                    .as_str()
                    .expect("fixture field");
                let bytes = STANDARD.decode(b64).expect("base64");
                let tx: VersionedTransaction = wincode::deserialize(&bytes)
                    .unwrap_or_else(|e| panic!("{name} failed to decode: {e:?}"));
                (tx, bytes)
            };

            {
                let (tx, bytes) = decode("legacy");
                assert!(matches!(tx.message, VersionedMessage::Legacy(_)));
                let sigs = tx.signatures.clone();
                let out = convert::transaction(tx);
                let msg = out.message.expect("message");

                assert!(!msg.versioned, "a legacy transaction must stay unversioned");
                assert!(msg.config.is_none(), "legacy must never gain a config");
                assert!(msg.address_table_lookups.is_empty());
                assert_eq!(msg.recent_blockhash.len(), 32);
                assert!(!msg.instructions.is_empty());
                assert_eq!(
                    out.signatures,
                    sigs.iter().map(|s| s.as_ref().to_vec()).collect::<Vec<_>>()
                );
                assert_eq!(bytes.len(), 451, "fixture size drifted");
            }

            {
                let (tx, _) = decode("v0");
                assert!(matches!(tx.message, VersionedMessage::V0(_)));
                let out = convert::transaction(tx);
                let msg = out.message.expect("message");

                assert!(msg.versioned);
                assert!(
                    msg.config.is_none(),
                    "V0 must not gain a config, or it reads as V1 downstream"
                );
                assert!(msg.address_table_lookups.is_empty());
            }

            {
                let (tx, _) = decode("v0_with_alt");
                let VersionedMessage::V0(ref v0) = tx.message else {
                    panic!("fixture is not V0")
                };
                let expected: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = v0
                    .address_table_lookups
                    .iter()
                    .map(|l| {
                        (
                            l.account_key.as_ref().to_vec(),
                            l.writable_indexes.clone(),
                            l.readonly_indexes.clone(),
                        )
                    })
                    .collect();
                assert!(!expected.is_empty(), "fixture should carry lookups");

                let out = convert::transaction(tx);
                let msg = out.message.expect("message");

                assert!(msg.versioned);
                assert!(msg.config.is_none());
                assert_eq!(msg.address_table_lookups.len(), expected.len());
                for (got, want) in msg.address_table_lookups.iter().zip(&expected) {
                    assert_eq!(got.account_key, want.0);
                    assert_eq!(got.writable_indexes, want.1);
                    assert_eq!(got.readonly_indexes, want.2);
                }
            }
        }

        /// Real V1 transactions captured from devnet, decoded with the same
        /// `wincode::deserialize` call jetstreamer-firehose makes, then converted. The
        /// corpus spans 196 to 3276 bytes, two of them above the old 1232-byte cap.
        #[test]
        fn real_devnet_v1_transactions_convert_losslessly() {
            use base64::{engine::general_purpose::STANDARD, Engine as _};

            let raw = include_str!("../tests/fixtures/devnet_v1_transactions.json");
            let fixtures: serde_json::Value = serde_json::from_str(raw).expect("fixture json");

            let mut seen_over_cap = 0;

            for (name, f) in fixtures.as_object().expect("object") {
                let bytes = STANDARD
                    .decode(f["transaction_base64"].as_str().expect("b64"))
                    .expect("base64");
                let expected_len = f["serialized_len"].as_u64().expect("len") as usize;
                assert_eq!(bytes.len(), expected_len, "{name}: fixture length drifted");

                assert_eq!(
                    bytes[0],
                    solana_message::v1::V1_PREFIX,
                    "{name}: not V1 on the wire"
                );

                let tx: VersionedTransaction = wincode::deserialize(&bytes)
                    .unwrap_or_else(|e| panic!("{name}: real V1 bytes failed to decode: {e:?}"));

                // The failure this whole change exists to prevent.
                let VersionedMessage::V1(ref msg) = tx.message else {
                    panic!("{name}: real V1 transaction decoded as something other than V1")
                };

                let out = convert::transaction(tx.clone());
                let proto_msg = out.message.expect("message");

                assert!(proto_msg.versioned, "{name}");
                assert!(
                    proto_msg.address_table_lookups.is_empty(),
                    "{name}: V1 must carry no address table lookups"
                );

                let config = proto_msg
                    .config
                    .unwrap_or_else(|| panic!("{name}: real V1 lost its config"));
                assert_eq!(config.priority_fee, msg.config.priority_fee, "{name}");
                assert_eq!(
                    config.compute_unit_limit, msg.config.compute_unit_limit,
                    "{name}"
                );
                assert_eq!(
                    config.loaded_accounts_data_size_limit,
                    msg.config.loaded_accounts_data_size_limit,
                    "{name}"
                );
                assert_eq!(config.heap_size, msg.config.heap_size, "{name}");

                assert_eq!(
                    proto_msg.recent_blockhash,
                    msg.lifetime_specifier.as_ref().to_vec(),
                    "{name}: lifetime specifier"
                );
                assert_eq!(
                    proto_msg.account_keys,
                    msg.account_keys
                        .iter()
                        .map(|k| k.as_ref().to_vec())
                        .collect::<Vec<_>>(),
                    "{name}: account keys"
                );
                assert_eq!(
                    proto_msg.instructions.len(),
                    msg.instructions.len(),
                    "{name}: instruction count"
                );
                assert_eq!(
                    out.signatures,
                    tx.signatures
                        .iter()
                        .map(|s| s.as_ref().to_vec())
                        .collect::<Vec<_>>(),
                    "{name}: signatures"
                );

                // Re-serializing the decoded transaction reproduces the bytes
                // the validator produced, so nothing was lost on the way in.
                assert_eq!(
                    wincode::serialize(&tx).expect("serialize"),
                    bytes,
                    "{name}: real V1 transaction did not round-trip"
                );

                if expected_len > 1232 {
                    seen_over_cap += 1;
                }
            }

            assert!(
                seen_over_cap >= 2,
                "corpus must keep transactions above the old 1232-byte cap"
            );
        }

        /// The whole chain, on bytes a validator produced.
        ///
        /// The other tests each cover a segment: real bytes into the conversion,
        /// or synthetic bytes from the conversion into core. Neither shows that
        /// a real V1 transaction survives all the way to the field a consumer
        /// reads, which is the claim that matters.
        #[test]
        fn real_devnet_v1_config_reaches_instruction_shared() {
            use base64::{engine::general_purpose::STANDARD, Engine as _};
            use shipstern_core::{instruction::InstructionUpdate, TransactionUpdate};
            use yellowstone_grpc_proto::{
                geyser::SubscribeUpdateTransactionInfo, solana::storage::confirmed_block as proto,
            };

            let raw = include_str!("../tests/fixtures/devnet_v1_transactions.json");
            let fixtures: serde_json::Value = serde_json::from_str(raw).expect("fixture json");

            for name in ["v1_all_config_fields", "v1_over_1232", "v1_small"] {
                let f = &fixtures[name];
                let bytes = STANDARD
                    .decode(f["transaction_base64"].as_str().expect("b64"))
                    .expect("base64");

                let tx: VersionedTransaction = wincode::deserialize(&bytes).expect("decode");
                let VersionedMessage::V1(ref msg) = tx.message else {
                    panic!("{name}: not V1")
                };
                let want = msg.config;
                let signature = tx.signatures[0].as_ref().to_vec();

                let txn = TransactionUpdate {
                    slot: f["slot"].as_u64().expect("slot"),
                    bank_id: 0,
                    transaction: Some(SubscribeUpdateTransactionInfo {
                        signature,
                        is_vote: false,
                        transaction: Some(convert::transaction(tx)),
                        meta: Some(proto::TransactionStatusMeta {
                            inner_instructions_none: true,
                            log_messages_none: true,
                            return_data_none: true,
                            ..Default::default()
                        }),
                        index: 0,
                    }),
                };

                let instructions = InstructionUpdate::build_from_txn(&txn)
                    .unwrap_or_else(|e| panic!("{name}: core rejected a real V1 txn: {e:?}"));
                assert!(!instructions.is_empty(), "{name}: no instructions");

                let got = instructions[0]
                    .shared
                    .transaction_config
                    .as_ref()
                    .unwrap_or_else(|| panic!("{name}: real V1 config lost before parsers"));

                assert_eq!(got.priority_fee, want.priority_fee, "{name}");
                assert_eq!(got.compute_unit_limit, want.compute_unit_limit, "{name}");
                assert_eq!(
                    got.loaded_accounts_data_size_limit, want.loaded_accounts_data_size_limit,
                    "{name}"
                );
                assert_eq!(got.heap_size, want.heap_size, "{name}");
            }
        }

        /// The one real fixture that sets every config field, checked against
        /// the values the validator actually wrote rather than against itself.
        #[test]
        fn real_devnet_v1_config_values_are_carried_through() {
            use base64::{engine::general_purpose::STANDARD, Engine as _};

            let raw = include_str!("../tests/fixtures/devnet_v1_transactions.json");
            let fixtures: serde_json::Value = serde_json::from_str(raw).expect("fixture json");
            let f = &fixtures["v1_all_config_fields"];

            let bytes = STANDARD
                .decode(f["transaction_base64"].as_str().expect("b64"))
                .expect("base64");
            let tx: VersionedTransaction = wincode::deserialize(&bytes).expect("decode");

            let config = convert::transaction(tx)
                .message
                .expect("message")
                .config
                .expect("config");

            // Mask 0x1f: priority fee, CU limit, loaded-accounts size, heap.
            assert!(config.priority_fee.is_some(), "priority_fee should be set");
            assert!(config.compute_unit_limit.is_some());
            assert!(config.loaded_accounts_data_size_limit.is_some());
            assert!(config.heap_size.is_some(), "heap_size should be set");

            // This fixture is 1296 bytes: a V1 transaction that also happens to
            // exceed the pre-V1 transaction size cap.
            assert_eq!(bytes.len(), 1296);
        }

        /// Malformed V1 input must fail loudly, not decode as V0 or as a complete
        /// message. Each case pins observed upstream behaviour, so a dependency bump
        /// that loosens one fails here.
        #[test]
        fn malformed_v1_input_is_rejected_rather_than_misread() {
            let tx = signed(v1_message(
                TransactionConfig::empty()
                    .with_priority_fee(1)
                    .with_heap_size(65_536),
            ));
            let wire = wincode::serialize(&tx).expect("serialize");

            // Truncation at every interesting boundary: inside the header, at
            // the config mask, mid-payload, and one byte short.
            for cut in [1usize, 8, 40, 41, wire.len() / 2, wire.len() - 1] {
                let decoded: Result<VersionedTransaction, _> = wincode::deserialize(&wire[..cut]);
                assert!(
                    decoded.is_err(),
                    "truncating to {cut} of {} bytes decoded anyway",
                    wire.len()
                );
            }

            // Byte 0 is the V1 prefix, bytes 1..4 the header, 4..8 the config
            // mask. An unknown mask bit means a config field this build cannot
            // represent, so decoding must refuse rather than drop it.
            {
                let mut unknown_bit = wire.clone();
                unknown_bit[7] |= 0b0100_0000;
                let decoded: Result<VersionedTransaction, _> = wincode::deserialize(&unknown_bit);
                assert!(decoded.is_err(), "unknown config-mask bit was accepted");
            }

            // The priority fee occupies two mask bits and both must be set.
            {
                let mut half = wire.clone();
                half[4] = (half[4] & !0b11) | 0b01;
                let decoded: Result<VersionedTransaction, _> = wincode::deserialize(&half);
                assert!(decoded.is_err(), "half-set priority fee bits were accepted");
            }

            // A V1 message behind a Legacy/V0 signature count. Upstream keeps
            // its own test for this shape; the risk is a reader that finds the
            // 0x81 after the count and treats the whole thing as versioned.
            {
                let mut legacy_shaped = vec![0x00u8];
                legacy_shaped.extend_from_slice(&wire);
                let decoded: Result<VersionedTransaction, _> = wincode::deserialize(&legacy_shaped);
                assert!(
                    decoded.is_err(),
                    "a V1 message behind a signature count must not decode"
                );
            }

            // Observed, and pinned because it is the one permissive case:
            // trailing bytes past the encoded transaction are ignored rather
            // than rejected. Recorded so a change in that behaviour is visible.
            {
                let mut padded = wire.clone();
                padded.push(0xff);
                let decoded: VersionedTransaction =
                    wincode::deserialize(&padded).expect("trailing bytes are tolerated");
                assert!(matches!(decoded.message, VersionedMessage::V1(_)));
            }
        }

        /// V1 raised the size ceiling from 1232 to 4096 bytes. Nothing is lost or
        /// reordered at any size, and 4097 still round-trips: the validator enforces
        /// the limit, so shipstern must not add its own.
        #[test]
        fn v1_conversion_is_size_agnostic_across_the_old_1232_cap() {
            for target in [1232usize, 1233, 2048, 3072, 4095, 4096, 4097] {
                let tx = v1_transaction_of_wire_size(target);
                let original = wincode::serialize(&tx).expect("serialize");
                assert_eq!(original.len(), target);

                let VersionedMessage::V1(ref want) = tx.message else {
                    unreachable!("constructed as V1")
                };

                let decoded: VersionedTransaction =
                    wincode::deserialize(&original).expect("v1 bytes must decode");

                let VersionedMessage::V1(ref got) = decoded.message else {
                    panic!("{target}-byte transaction decoded as something other than V1")
                };

                // Every field, not just the ones the conversion reads.
                assert_eq!(got, want, "{target}: decoded message differs");
                assert_eq!(decoded.signatures, tx.signatures, "{target}: signatures");
                assert_eq!(
                    decoded.message.serialize(),
                    tx.message.serialize(),
                    "{target}: message bytes"
                );

                let out = convert::transaction(decoded);
                let msg = out.message.expect("message");

                assert!(msg.versioned);
                assert!(msg.address_table_lookups.is_empty());

                let config = msg.config.expect("{target}-byte V1 lost its config");
                assert_eq!(config.priority_fee, want.config.priority_fee);
                assert_eq!(config.compute_unit_limit, want.config.compute_unit_limit);

                // The payload that makes up the bulk of these sizes survives
                // byte for byte, which is what a truncation bug would break.
                assert_eq!(msg.instructions.len(), want.instructions.len());
                assert_eq!(
                    msg.instructions[0].data, want.instructions[0].data,
                    "{target}: instruction data"
                );
                assert_eq!(
                    msg.account_keys,
                    want.account_keys
                        .iter()
                        .map(|k| k.as_ref().to_vec())
                        .collect::<Vec<_>>(),
                    "{target}: account keys"
                );
                assert_eq!(
                    msg.recent_blockhash,
                    want.lifetime_specifier.as_ref().to_vec(),
                    "{target}: lifetime specifier"
                );
                assert_eq!(
                    out.signatures,
                    tx.signatures
                        .iter()
                        .map(|s| s.as_ref().to_vec())
                        .collect::<Vec<_>>(),
                    "{target}: signatures through conversion"
                );

                assert_eq!(
                    wincode::serialize(&tx).expect("serialize"),
                    original,
                    "{target}-byte V1 did not round-trip"
                );
            }
        }
    }
}

mod convert {
    use jetstreamer_firehose::firehose::EntryData;
    use solana_message::{Hash, VersionedMessage};
    use solana_runtime::bank::{KeyedRewardsAndNumPartitions, RewardType};
    use solana_transaction::versioned::VersionedTransaction;
    use solana_transaction_status::{TransactionStatusMeta, TransactionTokenBalance};
    use yellowstone_grpc_proto::{
        geyser::SubscribeUpdateEntry, solana::storage::confirmed_block as proto,
    };

    /// Convert buffered firehose entries into the proto shape carried on
    /// `SubscribeUpdateBlock.entries`. Callers pass entries ordered by
    /// `entry_index` (e.g. from the per-slot `BTreeMap`).
    pub fn entries(buffered: impl IntoIterator<Item = EntryData>) -> Vec<SubscribeUpdateEntry> {
        buffered
            .into_iter()
            .map(|e| SubscribeUpdateEntry {
                slot: e.slot,
                index: e.entry_index as u64,
                num_hashes: e.num_hashes,
                hash: e.hash.to_bytes().to_vec(),
                executed_transaction_count: (e.transaction_indexes.end
                    - e.transaction_indexes.start)
                    as u64,
                starting_transaction_index: e.transaction_indexes.start as u64,
                bank_id: e.slot,
            })
            .collect()
    }

    /// Convert the firehose's `KeyedRewardsAndNumPartitions` into the proto
    /// `Rewards` that `SubscribeUpdateBlock` carries.
    ///
    /// Agave keeps only `commission_bps` (SIMD-0291), forwarded verbatim. The
    /// percent `commission` is still filled for `shipstern-block-meta-parser`, but
    /// only when the bps divide evenly, so it never reports a rounded commission.
    ///
    /// Example output:
    ///
    /// ```text, ignore
    /// commission_bps: Some(700)  -> commission: "7",  commission_bps: "700"
    /// commission_bps: Some(1234) -> commission: "",   commission_bps: "1234"
    /// commission_bps: None       -> commission: "",   commission_bps: ""
    /// ```
    ///
    pub fn keyed_rewards(keyed: &KeyedRewardsAndNumPartitions) -> proto::Rewards {
        let rewards = keyed
            .keyed_rewards
            .iter()
            .map(|(address, info)| {
                let reward_type = match info.reward_type {
                    RewardType::Fee => proto::RewardType::Fee,
                    RewardType::Rent => proto::RewardType::Rent,
                    RewardType::Staking => proto::RewardType::Staking,
                    RewardType::Voting => proto::RewardType::Voting,
                    RewardType::DeactivatedStake => proto::RewardType::DeactivatedStake,
                    RewardType::VATDebit => proto::RewardType::VatDebit,
                } as i32;

                proto::Reward {
                    pubkey: address.to_string(),
                    lamports: info.lamports,
                    post_balance: info.post_balance,
                    reward_type,
                    commission: info
                        .commission_bps
                        .filter(|bps| bps % 100 == 0)
                        .map(|bps| (bps / 100).to_string())
                        .unwrap_or_default(),
                    commission_bps: info
                        .commission_bps
                        .map(|bps| bps.to_string())
                        .unwrap_or_default(),
                }
            })
            .collect();

        proto::Rewards {
            rewards,
            num_partitions: keyed
                .num_partitions
                .map(|num_partitions| proto::NumPartitions { num_partitions }),
        }
    }

    /// The three message fields that depend on the version. Every match arm in
    /// [`transaction`] states all three instead of inheriting a default.
    ///
    /// Example output:
    ///
    /// ```text, ignore
    /// Legacy -> versioned: false, address_table_lookups: [],     config: None
    /// V0     -> versioned: true,  address_table_lookups: [..],   config: None
    /// V1     -> versioned: true,  address_table_lookups: [],     config: Some(..)
    /// ```
    ///
    struct MessageParts {
        header: solana_message::MessageHeader,
        account_keys: Vec<solana_pubkey::Pubkey>,
        /// Legacy and V0 call this `recent_blockhash`, V1 calls it
        /// `lifetime_specifier`. All three hold a [`Hash`] and the proto
        /// carries them in the same field.
        lifetime: Hash,
        instructions: Vec<solana_message::compiled_instruction::CompiledInstruction>,
        versioned: bool,
        address_table_lookups: Vec<proto::MessageAddressTableLookup>,
        config: Option<proto::TransactionConfig>,
    }

    pub fn transaction(tx: VersionedTransaction) -> proto::Transaction {
        let signatures = tx.signatures.iter().map(|s| s.as_ref().to_vec()).collect();

        let message = {
            let parts = match tx.message {
                VersionedMessage::Legacy(msg) => MessageParts {
                    header: msg.header,
                    account_keys: msg.account_keys,
                    lifetime: msg.recent_blockhash,
                    instructions: msg.instructions,
                    versioned: false,
                    address_table_lookups: vec![],
                    config: None,
                },
                VersionedMessage::V0(msg) => MessageParts {
                    header: msg.header,
                    account_keys: msg.account_keys,
                    lifetime: msg.recent_blockhash,
                    instructions: msg.instructions,
                    versioned: true,
                    address_table_lookups: msg
                        .address_table_lookups
                        .into_iter()
                        .map(|l| proto::MessageAddressTableLookup {
                            account_key: l.account_key.as_ref().to_vec(),
                            writable_indexes: l.writable_indexes,
                            readonly_indexes: l.readonly_indexes,
                        })
                        .collect(),
                    config: None,
                },
                // V1 (SIMD-0385) inlines the compute budget config and drops lookup tables.
                // `config` is always `Some`: the proto marks V1 by its presence, so `None`
                // would downgrade the message to V0 on the wire.
                VersionedMessage::V1(msg) => MessageParts {
                    header: msg.header,
                    account_keys: msg.account_keys,
                    lifetime: msg.lifetime_specifier,
                    instructions: msg.instructions,
                    versioned: true,
                    address_table_lookups: vec![],
                    config: Some(proto::TransactionConfig {
                        priority_fee: msg.config.priority_fee,
                        compute_unit_limit: msg.config.compute_unit_limit,
                        loaded_accounts_data_size_limit: msg.config.loaded_accounts_data_size_limit,
                        heap_size: msg.config.heap_size,
                    }),
                },
            };

            proto::Message {
                header: Some(proto::MessageHeader {
                    num_required_signatures: parts.header.num_required_signatures as u32,
                    num_readonly_signed_accounts: parts.header.num_readonly_signed_accounts as u32,
                    num_readonly_unsigned_accounts: parts.header.num_readonly_unsigned_accounts
                        as u32,
                }),
                account_keys: parts
                    .account_keys
                    .iter()
                    .map(|k| k.as_ref().to_vec())
                    .collect(),
                recent_blockhash: parts.lifetime.to_bytes().to_vec(),
                instructions: parts
                    .instructions
                    .into_iter()
                    .map(|ix| proto::CompiledInstruction {
                        program_id_index: ix.program_id_index as u32,
                        accounts: ix.accounts,
                        data: ix.data,
                    })
                    .collect(),
                versioned: parts.versioned,
                address_table_lookups: parts.address_table_lookups,
                config: parts.config,
            }
        };

        proto::Transaction {
            signatures,
            message: Some(message),
        }
    }

    pub fn transaction_status_meta(meta: TransactionStatusMeta) -> proto::TransactionStatusMeta {
        let inner_instructions_none = meta.inner_instructions.is_none();
        let log_messages_none = meta.log_messages.is_none();
        let return_data_none = meta.return_data.is_none();

        proto::TransactionStatusMeta {
            err: meta.status.err().map(|e| proto::TransactionError {
                err: wincode::serialize(&e).unwrap_or_default(),
            }),
            fee: meta.fee,
            pre_balances: meta.pre_balances,
            post_balances: meta.post_balances,
            inner_instructions: meta
                .inner_instructions
                .into_iter()
                .flatten()
                .map(|ix| proto::InnerInstructions {
                    index: ix.index as u32,
                    instructions: ix
                        .instructions
                        .into_iter()
                        .map(|i| proto::InnerInstruction {
                            program_id_index: i.instruction.program_id_index as u32,
                            accounts: i.instruction.accounts,
                            data: i.instruction.data,
                            stack_height: i.stack_height,
                        })
                        .collect(),
                })
                .collect(),
            inner_instructions_none,
            log_messages: meta.log_messages.unwrap_or_default(),
            log_messages_none,
            pre_token_balances: meta
                .pre_token_balances
                .into_iter()
                .flatten()
                .map(convert_token_balance)
                .collect(),
            post_token_balances: meta
                .post_token_balances
                .into_iter()
                .flatten()
                .map(convert_token_balance)
                .collect(),
            rewards: meta
                .rewards
                .into_iter()
                .flatten()
                .map(|r| proto::Reward {
                    pubkey: r.pubkey,
                    lamports: r.lamports,
                    post_balance: r.post_balance,
                    reward_type: match r.reward_type {
                        Some(RewardType::Fee) => proto::RewardType::Fee as i32,
                        Some(RewardType::Rent) => proto::RewardType::Rent as i32,
                        Some(RewardType::Staking) => proto::RewardType::Staking as i32,
                        Some(RewardType::Voting) => proto::RewardType::Voting as i32,
                        Some(RewardType::DeactivatedStake) => {
                            proto::RewardType::DeactivatedStake as i32
                        },
                        Some(RewardType::VATDebit) => proto::RewardType::VatDebit as i32,
                        None => proto::RewardType::Unspecified as i32,
                    },
                    // Unlike `RewardInfo`, `solana_transaction_status::Reward`
                    // kept both fields, so each one is forwarded from its own
                    // source rather than derived from the other.
                    commission: r.commission.map(|c| c.to_string()).unwrap_or_default(),
                    commission_bps: r
                        .commission_bps
                        .map(|bps| bps.to_string())
                        .unwrap_or_default(),
                })
                .collect(),
            loaded_writable_addresses: meta
                .loaded_addresses
                .writable
                .iter()
                .map(|k| k.as_ref().to_vec())
                .collect(),
            loaded_readonly_addresses: meta
                .loaded_addresses
                .readonly
                .iter()
                .map(|k| k.as_ref().to_vec())
                .collect(),
            return_data: meta.return_data.map(|r| proto::ReturnData {
                program_id: r.program_id.as_ref().to_vec(),
                data: r.data,
            }),
            return_data_none,
            compute_units_consumed: meta.compute_units_consumed,
            cost_units: None,
        }
    }

    fn convert_token_balance(tb: TransactionTokenBalance) -> proto::TokenBalance {
        proto::TokenBalance {
            account_index: tb.account_index as u32,
            mint: tb.mint,
            ui_token_amount: Some(proto::UiTokenAmount {
                ui_amount: tb.ui_token_amount.ui_amount.unwrap_or_default(),
                decimals: tb.ui_token_amount.decimals as u32,
                amount: tb.ui_token_amount.amount,
                ui_amount_string: tb.ui_token_amount.ui_amount_string,
            }),
            owner: tb.owner,
            program_id: tb.program_id,
        }
    }
}

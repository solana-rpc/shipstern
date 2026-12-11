use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{atomic::AtomicBool, Arc},
};

use agave_snapshots::{
    paths::{
        get_highest_full_snapshot_archive_info, get_highest_incremental_snapshot_archive_info,
    },
    snapshot_archive_info::SnapshotArchiveInfoGetter,
    snapshot_config::{SnapshotConfig, SnapshotUsage},
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use shipstern::{
    sources::{FromConfig, SourceContext, SourceExitStatus, SourceTrait},
    Error as ShipsternError,
};
use shipstern_core::{AccountFilter, Filters, Pubkey};
use solana_account::ReadableAccount;
use solana_accounts_db::{
    accounts_db::AccountsDbConfig,
    is_loadable::IsLoadable,
    utils::{create_all_accounts_run_and_snapshot_dirs, move_and_async_delete_path_contents},
};
use solana_genesis_utils::open_genesis_config;
use solana_runtime::{
    bank::Bank, runtime_config::RuntimeConfig, snapshot_bank_utils, snapshot_utils,
};
use tokio::sync::mpsc;
use yellowstone_grpc_proto::geyser::{
    subscribe_update::UpdateOneof, SlotStatus, SubscribeUpdate, SubscribeUpdateAccount,
    SubscribeUpdateAccountInfo, SubscribeUpdateSlot,
};

const MAX_GENESIS_ARCHIVE_UNPACKED_SIZE: u64 = 10485760;

pub struct SolanaSnapshot {
    pub bank: Arc<Bank>,
    pub slot: u64,
}

impl SolanaSnapshot {
    pub fn load_ledger<P: Into<PathBuf>>(ledger_path: P) -> Result<Self, ShipsternError> {
        let ledger_path = ledger_path.into();

        tracing::info!("Opening genesis config from {:?}", ledger_path);
        let genesis_config = open_genesis_config(&ledger_path, MAX_GENESIS_ARCHIVE_UNPACKED_SIZE)
            .map_err(|e| {
            ShipsternError::Io(std::io::Error::other(format!(
                "Failed to open genesis config: {e}"
            )))
        })?;

        // `base_working_path` and `memlock_budget_size` were dropped from
        // `AccountsDbConfig` in accounts-db 4.x.
        let accounts_db_config = AccountsDbConfig {
            skip_initial_hash_calc: true,
            ..AccountsDbConfig::default()
        };

        let snapshot_path = ledger_path.join("snapshots");
        let account_path = ledger_path.join("accounts");
        let snapshot_config = SnapshotConfig {
            usage: SnapshotUsage::LoadOnly,
            full_snapshot_archives_dir: snapshot_path.clone(),
            incremental_snapshot_archives_dir: snapshot_path.clone(),
            bank_snapshots_dir: snapshot_path,
            ..SnapshotConfig::default()
        };

        let (account_run_paths, _account_snapshot_paths) =
            create_all_accounts_run_and_snapshot_dirs(&[account_path]).map_err(|e| {
                ShipsternError::Io(std::io::Error::other(format!(
                    "Failed to create account paths: {e}"
                )))
            })?;
        let account_paths = account_run_paths;

        let Some(full_snapshot_archive_info) =
            get_highest_full_snapshot_archive_info(&snapshot_config.full_snapshot_archives_dir)
        else {
            return Err(ShipsternError::Io(std::io::Error::other(format!(
                "No loadable snapshot found under {:?}",
                snapshot_config.full_snapshot_archives_dir
            ))));
        };

        let incremental_snapshot_archive_info = get_highest_incremental_snapshot_archive_info(
            &snapshot_config.incremental_snapshot_archives_dir,
            full_snapshot_archive_info.slot(),
        );

        let latest_snapshot_archive_slot = std::cmp::max(
            full_snapshot_archive_info.slot(),
            incremental_snapshot_archive_info
                .as_ref()
                .map(SnapshotArchiveInfoGetter::slot)
                .unwrap_or(0),
        );

        // The same branch as solana-ledger `try_load_bank_forks_from_snapshot` with `WhenNewest`.
        let fastboot_snapshot =
            snapshot_utils::get_highest_loadable_bank_snapshot(&snapshot_config)
                .filter(|bank_snapshot| bank_snapshot.slot >= latest_snapshot_archive_slot);

        let bank = if let Some(fastboot_snapshot) = fastboot_snapshot {
            tracing::info!(
                "Loading bank from snapshot dir {:?}",
                fastboot_snapshot.snapshot_dir
            );
            snapshot_bank_utils::bank_from_snapshot_dir(
                &account_paths,
                &fastboot_snapshot,
                &genesis_config,
                &RuntimeConfig::default(),
                None,  // debug_keys
                None,  // leader_for_tests
                None,  // limit_load_slot_count_from_snapshot
                false, // verify_index
                accounts_db_config,
                None, // accounts_update_notifier
                Arc::new(AtomicBool::new(false)),
            )
            .map_err(|e| {
                ShipsternError::Io(std::io::Error::other(format!(
                    "Failed to load bank from snapshot dir {:?}: {e}",
                    fastboot_snapshot.snapshot_path()
                )))
            })?
        } else {
            // The archive unpacks into the run dirs, so the state of an earlier run goes first.
            {
                snapshot_utils::purge_all_bank_snapshots(&snapshot_config.bank_snapshots_dir);

                for account_path in &account_paths {
                    move_and_async_delete_path_contents(account_path);
                }

                snapshot_utils::wipe_account_snapshot_dirs(&account_paths);
            }

            tracing::info!("Loading bank from snapshot archives");
            snapshot_bank_utils::bank_from_snapshot_archives(
                &account_paths,
                &full_snapshot_archive_info,
                incremental_snapshot_archive_info.as_ref(),
                &snapshot_config,
                &genesis_config,
                &RuntimeConfig::default(),
                None,  // debug_keys
                None,  // leader_for_tests
                None,  // limit_load_slot_count_from_snapshot
                true,  // accounts_db_skip_shrink
                false, // accounts_db_force_initial_clean
                false, // verify_index
                accounts_db_config,
                None, // accounts_update_notifier
                Arc::new(AtomicBool::new(false)),
            )
            .map_err(|e| {
                let incremental_snapshot_archive =
                    incremental_snapshot_archive_info.as_ref().map_or_else(
                        || "none".to_string(),
                        |info| info.path().display().to_string(),
                    );

                ShipsternError::Io(std::io::Error::other(format!(
                    "Failed to load bank from snapshot archives: {e}, full snapshot archive: {}, \
                     incremental snapshot archive: {incremental_snapshot_archive}",
                    full_snapshot_archive_info.path().display(),
                )))
            })?
        };

        let slot = bank.slot();

        Ok(Self {
            bank: Arc::new(bank),
            slot,
        })
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, clap::Args)]
pub struct SolanaSnapshotConfig {
    /// The path to the ledger directory.
    ///
    /// The directory should have the following structure:
    ///
    /// ```text
    /// ~/ledger$ tree
    /// .
    /// ├── genesis.bin
    /// ├── genesis.tar.bz2
    /// └── snapshots
    ///     ├── snapshot-[...].tar.zst
    ///     └── incremental-snapshot-[...].tar.zst
    /// ```
    ///
    /// A bank snapshot at the newest archive's slot or newer is loaded in place of the archives.
    ///
    /// Loading from the archives deletes every bank snapshot under `snapshots/` and the contents
    /// of `accounts/`. Do not use the directory of a running validator.
    pub ledger_path: PathBuf,
    pub channel_size: usize,
}

/// A `Source` implementation for the Solana Snapshot API.
#[derive(Debug)]
pub struct SolanaSnapshotSource {
    config: SolanaSnapshotConfig,
}

/// A parser's account prefilter, matched as in yellowstone-grpc `match_account` and `match_filter`:
/// <https://github.com/rpcpool/yellowstone-grpc/blob/b408d1fa01458b90818fc4ba99831a6b254cbf26/yellowstone-grpc-geyser/src/plugin/filter/filter.rs#L487-L559>
struct AccountMatcher {
    filter_id: String,
    accounts: HashSet<Pubkey>,
    owners: HashSet<Pubkey>,
    filters: Vec<AccountFilter>,
}

/// The account prefilters a snapshot account can match. One that requires a signature is left out.
struct AccountMatchers {
    matchers: Vec<AccountMatcher>,
}

impl AccountMatchers {
    fn new(filters: &Filters) -> Self {
        let matchers: Vec<AccountMatcher> = filters
            .parsers_filters
            .iter()
            .filter_map(|(filter_id, prefilter)| {
                let account = prefilter.account.as_ref()?;

                if account.nonempty_txn_signature == Some(true) {
                    tracing::warn!(
                        %filter_id,
                        "This account prefilter requires a transaction signature, which snapshot \
                         accounts do not carry, so it receives no accounts"
                    );
                    return None;
                }

                Some(AccountMatcher {
                    filter_id: filter_id.clone(),
                    accounts: account
                        .accounts
                        .iter()
                        .chain(account.cuckoo_accounts.iter())
                        .copied()
                        .collect(),
                    owners: account.owners.clone(),
                    filters: account.filters.iter().map(AccountFilter::decoded).collect(),
                })
            })
            .collect();

        for m in matchers
            .iter()
            .filter(|m| m.accounts.is_empty() && m.owners.is_empty())
        {
            tracing::warn!(
                filter_id = %m.filter_id,
                "This account prefilter sets no keys or owners, so the snapshot source sends \
                 every account that passes its data filters"
            );
        }

        Self { matchers }
    }

    fn is_empty(&self) -> bool { self.matchers.is_empty() }

    fn matching(&self, pubkey: &Pubkey, owner: &Pubkey, data: &[u8], lamports: u64) -> Vec<String> {
        self.matchers
            .iter()
            .filter(|m| m.accounts.is_empty() || m.accounts.contains(pubkey))
            .filter(|m| m.owners.is_empty() || m.owners.contains(owner))
            .filter(|m| m.filters.iter().all(|f| f.matches(data, lamports)))
            .map(|m| m.filter_id.clone())
            .collect()
    }
}

impl FromConfig for SolanaSnapshotSource {
    type Config = SolanaSnapshotConfig;

    fn from_config(config: Self::Config) -> Self { Self { config } }
}

#[async_trait]
impl SourceTrait for SolanaSnapshotSource {
    async fn connect(&self, ctx: SourceContext) -> Result<SourceExitStatus, ShipsternError> {
        let SourceContext { filters, tx, .. } = ctx;

        let account_matchers = AccountMatchers::new(&filters);

        // Loading the bank can take minutes and would hold a Tokio worker.
        let ledger_path = self.config.ledger_path.clone();
        let solana_snapshot =
            tokio::task::spawn_blocking(move || SolanaSnapshot::load_ledger(ledger_path))
                .await
                .map_err(|e| {
                    ShipsternError::Io(std::io::Error::other(format!(
                        "Snapshot load task failed: {e}"
                    )))
                })??;
        let snapshot_slot = solana_snapshot.slot;

        let slot_filters = filters
            .parsers_filters
            .iter()
            .filter_map(|(key, parser_filter)| parser_filter.slot.map(|_| key.to_string()))
            .collect::<Vec<String>>();

        if tx
            .send(Ok(SubscribeUpdate {
                filters: slot_filters,
                created_at: None,
                update_oneof: Some(UpdateOneof::Slot(SubscribeUpdateSlot {
                    slot: snapshot_slot,
                    parent: None,
                    status: SlotStatus::SlotFinalized.into(),
                    dead_error: None,
                    bank_id: Some(snapshot_slot),
                })),
            }))
            .await
            .is_err()
        {
            return Ok(SourceExitStatus::ReceiverDropped);
        }

        let channel_size = self.config.channel_size;
        let (sync_tx, mut sync_rx) = mpsc::channel::<Event>(channel_size);

        let tx_sender = tx.clone();
        let sender_handle = tokio::spawn(async move {
            // A send fails only when the runtime stopped. Returning drops `sync_rx`, so the scan
            // sets `is_closed` and skips the rest, but `scan_all_accounts` still walks the ledger.
            while let Some(event) = sync_rx.recv().await {
                match event {
                    Event::AccountUpdate {
                        account_update,
                        filters,
                    } => {
                        if tx_sender
                            .send(Ok(SubscribeUpdate {
                                filters,
                                created_at: None,
                                update_oneof: Some(UpdateOneof::Account(account_update)),
                            }))
                            .await
                            .is_err()
                        {
                            return SourceExitStatus::ReceiverDropped;
                        }
                    },
                    Event::SnapshotFinished => break,
                }
            }

            SourceExitStatus::Completed
        });

        let scan_sync_tx = sync_tx.clone();
        let bank = solana_snapshot.bank.clone();

        let scan_handle = tokio::spawn(async move {
            tokio::task::spawn_blocking(move || {
                if account_matchers.is_empty() {
                    return Ok(());
                }

                tracing::info!("Scanning accounts for the account prefilters");
                let mut is_closed = false;

                // runtime 4.x made `AccountsDb::scan_accounts` private; `Bank`
                // exposes the same traversal through `scan_all_accounts`.
                bank.scan_all_accounts(|option| {
                    if is_closed {
                        return;
                    }
                    if let Some((pubkey, account, _slot)) = option {
                        if !account.is_loadable() {
                            return;
                        }

                        let owner = account.owner();
                        let filters = account_matchers.matching(
                            &Pubkey::from(pubkey.to_bytes()),
                            &Pubkey::from(owner.to_bytes()),
                            account.data(),
                            account.lamports(),
                        );

                        if filters.is_empty() {
                            return;
                        }

                        let event = Event::AccountUpdate {
                            account_update: SubscribeUpdateAccount {
                                account: Some(SubscribeUpdateAccountInfo {
                                    pubkey: pubkey.to_bytes().to_vec(),
                                    lamports: account.lamports(),
                                    owner: account.owner().to_bytes().to_vec(),
                                    executable: account.executable(),
                                    rent_epoch: account.rent_epoch(),
                                    data: account.data().to_vec(),
                                    write_version: 0,
                                    txn_signature: None,
                                }),
                                slot: snapshot_slot,
                                is_startup: true,
                                bank_id: None,
                            },
                            filters,
                        };

                        if scan_sync_tx.blocking_send(event).is_err() {
                            is_closed = true;
                        }
                    }
                })
                .map_err(|e| {
                    ShipsternError::Io(std::io::Error::other(format!("Scan failed: {e}")))
                })?;

                Ok(())
            })
            .await
            .map_err(|e| {
                ShipsternError::Io(std::io::Error::other(format!("Scan thread failed: {e}")))
            })
        });

        // A join error takes the same path as a scan error, so the sender ends before `connect`.
        let scan_result = scan_handle
            .await
            .map_err(|e| {
                ShipsternError::Io(std::io::Error::other(format!("Scan task failed: {e}")))
            })
            .flatten()
            .flatten();

        if let Err(error) = scan_result {
            drop(sync_tx);
            if let Err(e) = sender_handle.await {
                tracing::warn!(err = %e, "Snapshot sender task failed after a scan error");
            }

            return Err(error);
        }

        // Fails only when the sender task already stopped on a dropped receiver.
        let _ = sync_tx.send(Event::SnapshotFinished).await;
        drop(sync_tx);

        let status = sender_handle.await.map_err(|e| {
            ShipsternError::Io(std::io::Error::other(format!("Sender task failed: {e}")))
        })?;

        if matches!(status, SourceExitStatus::Completed) {
            tracing::info!("Snapshot source finished");
        }

        Ok(status)
    }
}
enum Event {
    AccountUpdate {
        account_update: SubscribeUpdateAccount,
        filters: Vec<String>,
    },
    SnapshotFinished,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_matchers_follow_the_prefilter_rules() {
        use shipstern_core::{AccountFilter, Prefilter};

        let key = Pubkey::new([1; 32]);
        let owner = Pubkey::new([2; 32]);
        let other = Pubkey::new([3; 32]);
        let cuckoo = Pubkey::new([4; 32]);
        let paired_key = Pubkey::new([5; 32]);
        let paired_owner = Pubkey::new([6; 32]);
        let filters = Filters::new(std::collections::HashMap::from([
            (
                "by-owner-sized".to_string(),
                Prefilter::builder()
                    .account_owners([owner])
                    .account_filters([AccountFilter::DataSize(4)])
                    .build()
                    .unwrap(),
            ),
            (
                "by-key".to_string(),
                Prefilter::builder().accounts([key]).build().unwrap(),
            ),
            (
                "by-cuckoo".to_string(),
                Prefilter::builder()
                    .account_cuckoo([cuckoo])
                    .build()
                    .unwrap(),
            ),
            (
                "key-and-owner".to_string(),
                Prefilter::builder()
                    .accounts([paired_key])
                    .account_owners([paired_owner])
                    .build()
                    .unwrap(),
            ),
            (
                "data-only".to_string(),
                Prefilter::builder()
                    .account_filters([AccountFilter::DataSize(8)])
                    .build()
                    .unwrap(),
            ),
            (
                "needs-signature".to_string(),
                Prefilter::builder()
                    .accounts_include_all()
                    .account_nonempty_txn_signature(true)
                    .build()
                    .unwrap(),
            ),
            (
                "no-signature".to_string(),
                Prefilter::builder()
                    .accounts_include_all()
                    .account_nonempty_txn_signature(false)
                    .account_filters([AccountFilter::DataSize(8)])
                    .build()
                    .unwrap(),
            ),
        ]));
        let m = AccountMatchers::new(&filters);
        let matching = |key, owner, len: usize| {
            let mut ids = m.matching(key, owner, &vec![0_u8; len], 0);
            ids.sort();
            ids
        };

        assert!(!m.is_empty(), "the scan starts");

        assert_eq!(matching(&other, &owner, 4), vec!["by-owner-sized"]);
        assert!(matching(&other, &owner, 5).is_empty(), "data size filter");
        assert_eq!(matching(&key, &other, 9), vec!["by-key"]);
        assert_eq!(matching(&cuckoo, &other, 9), vec!["by-cuckoo"]);
        assert!(matching(&other, &other, 4).is_empty());
        assert_eq!(matching(&key, &owner, 4), vec!["by-key", "by-owner-sized"]);

        // With keys and owners both set, an account needs both.
        assert_eq!(matching(&paired_key, &paired_owner, 9), vec![
            "key-and-owner"
        ]);
        assert!(
            matching(&paired_key, &other, 9).is_empty(),
            "owner not listed"
        );
        assert!(
            matching(&other, &paired_owner, 9).is_empty(),
            "key not listed"
        );

        // Without keys or owners, any account that passes the filters matches.
        // `nonempty_txn_signature(false)` matches, since a snapshot account has no signature.
        assert_eq!(matching(&other, &other, 8), vec![
            "data-only",
            "no-signature"
        ]);
        assert!(matching(&other, &other, 9).is_empty(), "data size filter");
    }
}

use std::{str::FromStr, time::Duration};

use async_trait::async_trait;
use shipstern::{
    sources::{FromConfig, SourceContext, SourceExitStatus, SourceTrait},
    CommitmentLevel, Error as ShipsternError,
};
use shipstern_core::{AccountFilter, AccountPrefilter, MemcmpData};
use solana_account_decoder_client_types::{UiAccount, UiAccountEncoding};
use solana_client::{
    nonblocking::rpc_client::RpcClient,
    rpc_config::{RpcAccountInfoConfig, RpcProgramAccountsConfig},
    rpc_filter::{Memcmp, RpcFilterType},
    rpc_request::{RpcRequest, MAX_MULTIPLE_ACCOUNTS},
    rpc_response::{OptionalContext, RpcKeyedAccount},
};
use solana_commitment_config::CommitmentConfig;
use solana_pubkey::Pubkey;
use tokio::task::JoinSet;
use yellowstone_grpc_proto::geyser::{
    subscribe_update::UpdateOneof, SubscribeUpdate, SubscribeUpdateAccount,
    SubscribeUpdateAccountInfo,
};

/// Why one fetch task stopped the source.
enum TaskStop {
    ReceiverDropped,
    Failed(String),
}

impl From<String> for TaskStop {
    fn from(msg: String) -> Self { Self::Failed(msg) }
}

/// A `Source` that reads accounts with `getProgramAccounts` and `getMultipleAccounts`. A reply
/// without a context slot fails the run.
#[derive(Debug)]
pub struct SolanaAccountsRpcSource {
    config: SolanaAccountsRpcConfig,
}

/// The configuration for the Solana Accounts RPC source.
#[derive(Debug, Clone, Default, serde::Deserialize, clap::Args)]
pub struct SolanaAccountsRpcConfig {
    /// The endpoint of the RPC server.
    #[arg(long, env)]
    pub endpoint: String,
    /// The timeout for the connection.
    #[arg(long, env)]
    pub timeout: u64,

    /// The commitment of the RPC calls. Unset gives confirmed.
    #[arg(long, env)]
    pub commitment_level: Option<CommitmentLevel>,
}

impl SolanaAccountsRpcSource {
    fn get_commitment_config(&self) -> CommitmentConfig {
        match self.config.commitment_level {
            Some(CommitmentLevel::Finalized) => CommitmentConfig::finalized(),
            Some(CommitmentLevel::Processed) => CommitmentConfig::processed(),
            _ => CommitmentConfig::confirmed(),
        }
    }
}

impl FromConfig for SolanaAccountsRpcSource {
    type Config = SolanaAccountsRpcConfig;

    fn from_config(config: Self::Config) -> Self { Self { config } }
}

/// The RPC form of `filter`. `Lamports` has none, so the client checks it.
fn rpc_filter(filter: &AccountFilter) -> Option<RpcFilterType> {
    match filter {
        AccountFilter::Memcmp { offset, data } => {
            // Sources pass `decoded()` filters, and validation rejects text that does not decode.
            let MemcmpData::Bytes(bytes) = data else {
                return None;
            };

            Some(RpcFilterType::Memcmp(Memcmp::new_base58_encoded(
                usize::try_from(*offset).ok()?,
                bytes,
            )))
        },
        AccountFilter::DataSize(size) => Some(RpcFilterType::DataSize(*size)),
        // Prefilter validation rejects `TokenAccountState(false)`.
        AccountFilter::TokenAccountState(_) => Some(RpcFilterType::TokenAccountState),
        AccountFilter::Lamports(_) => None,
    }
}

/// The update for `account`, or `None` when its owner is not in a non-empty `owners` or it fails
/// one of `filters`.
fn account_update(
    filter_id: &str,
    owners: &[Pubkey],
    filters: &[AccountFilter],
    slot: u64,
    pubkey: &Pubkey,
    account: UiAccount,
) -> Result<Option<SubscribeUpdate>, String> {
    let owner = Pubkey::from_str(&account.owner).map_err(|e| {
        format!(
            "Failed to parse owner {} for source: solana-rpc, filter: {filter_id}: {e}",
            account.owner
        )
    })?;

    // `getMultipleAccounts` takes no owner, so the client checks it for keyed accounts.
    if !owners.is_empty() && !owners.contains(&owner) {
        return Ok(None);
    }

    let Some(data) = account.data.decode() else {
        return Err(format!(
            "Failed to decode account data for {pubkey} from source: solana-rpc, filter: \
             {filter_id}"
        ));
    };

    // The RPC node applies no filter to keyed accounts and has no `Lamports` filter.
    if !filters
        .iter()
        .all(|filter| filter.matches(&data, account.lamports))
    {
        return Ok(None);
    }

    Ok(Some(SubscribeUpdate {
        filters: vec![filter_id.to_owned()],
        created_at: None,
        update_oneof: Some(UpdateOneof::Account(SubscribeUpdateAccount {
            account: Some(SubscribeUpdateAccountInfo {
                pubkey: pubkey.as_array().to_vec(),
                lamports: account.lamports,
                owner: owner.as_array().to_vec(),
                executable: account.executable,
                rent_epoch: account.rent_epoch,
                data,
                write_version: 0,
                txn_signature: None,
            }),
            slot,
            is_startup: true,
            bank_id: None,
        })),
    }))
}

async fn send_accounts(
    tx: &tokio::sync::mpsc::Sender<Result<SubscribeUpdate, yellowstone_grpc_proto::tonic::Status>>,
    filter_id: &str,
    owners: &[Pubkey],
    filters: &[AccountFilter],
    slot: u64,
    accounts: impl IntoIterator<Item = Result<(Pubkey, UiAccount), TaskStop>>,
) -> Result<(), TaskStop> {
    for account in accounts {
        let (pubkey, account) = account?;
        let Some(update) = account_update(filter_id, owners, filters, slot, &pubkey, account)?
        else {
            continue;
        };

        if tx.send(Ok(update)).await.is_err() {
            return Err(TaskStop::ReceiverDropped);
        }
    }

    Ok(())
}

/// How the source fetches the accounts of one prefilter. As on yellowstone-grpc, with keys set,
/// only those keys can match, and the owners narrow them further.
#[derive(Debug)]
enum AccountQuery {
    /// `getProgramAccounts` for each owner.
    Owners(Vec<Pubkey>),
    /// `getMultipleAccounts` for the keys. When `owners` is not empty, only accounts with a
    /// listed owner are kept.
    Keys {
        keys: Vec<Pubkey>,
        owners: Vec<Pubkey>,
    },
}

impl AccountQuery {
    /// `None` when the prefilter has neither keys nor owners. Such a prefilter asks for every
    /// account that passes its filters, which the RPC API cannot fetch.
    fn new(prefilter: &AccountPrefilter) -> Option<Self> {
        let keys = unique_keys(
            prefilter
                .accounts
                .iter()
                .chain(prefilter.cuckoo_accounts.iter()),
        );
        let owners: Vec<Pubkey> = prefilter
            .owners
            .iter()
            .map(|owner| Pubkey::new_from_array(owner.0))
            .collect();

        if !keys.is_empty() {
            return Some(Self::Keys { keys, owners });
        }

        if owners.is_empty() {
            return None;
        }

        Some(Self::Owners(owners))
    }
}

fn unique_keys<'a>(keys: impl Iterator<Item = &'a shipstern_core::Pubkey>) -> Vec<Pubkey> {
    keys.map(|key| Pubkey::new_from_array(key.0))
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect()
}

fn account_config(commitment: CommitmentConfig) -> RpcAccountInfoConfig {
    RpcAccountInfoConfig {
        encoding: Some(UiAccountEncoding::Base64),
        data_slice: None,
        commitment: Some(commitment),
        min_context_slot: None,
    }
}

#[async_trait]
impl SourceTrait for SolanaAccountsRpcSource {
    async fn connect(&self, ctx: SourceContext) -> Result<SourceExitStatus, ShipsternError> {
        let SourceContext { filters, tx, .. } = ctx;
        let config = &self.config;

        let mut tasks_set = JoinSet::new();

        for (filter_id, prefilter) in &filters.parsers_filters {
            let Some(account_prefilter) = &prefilter.account else {
                continue;
            };

            if account_prefilter.nonempty_txn_signature == Some(true) {
                tracing::warn!(
                    %filter_id,
                    "The solana-rpc source sends accounts without a transaction signature, and \
                     this account prefilter requires one, so it receives no accounts"
                );
                continue;
            }

            let client = || {
                RpcClient::new_with_timeout_and_commitment(
                    config.endpoint.clone(),
                    Duration::from_secs(config.timeout),
                    self.get_commitment_config(),
                )
            };

            let Some(query) = AccountQuery::new(account_prefilter) else {
                tracing::warn!(
                    %filter_id,
                    "The solana-rpc source fetches accounts by key or owner only, and this \
                     account prefilter sets neither, so it receives no accounts"
                );
                continue;
            };

            let filters: Vec<_> = account_prefilter
                .filters
                .iter()
                .map(AccountFilter::decoded)
                .collect();

            match query {
                AccountQuery::Owners(owners) => {
                    let rpc_filters: Vec<_> = filters.iter().filter_map(rpc_filter).collect();

                    for program_id in owners {
                        let tx = tx.clone();
                        let filter_id = filter_id.clone();
                        let filters = filters.clone();
                        let rpc_filters = rpc_filters.clone();
                        let client = client();

                        tasks_set.spawn(async move {
                            // `get_program_ui_accounts_with_config` drops the context slot, so
                            // this calls `send` to keep it. The server sets it to the bank it read:
                            // https://github.com/anza-xyz/agave/blob/a203300045b405f86c9c84308b2eae76af69ac3b/rpc/src/rpc.rs#L606-L674
                            let params = serde_json::json!([
                                program_id.to_string(),
                                RpcProgramAccountsConfig {
                                    // With no RPC filter, send null and not an empty
                                    // list, as `RpcClient::get_program_accounts` does.
                                    filters: (!rpc_filters.is_empty()).then_some(rpc_filters),
                                    // `send` does not add the client's commitment.
                                    account_config: account_config(client.commitment()),
                                    with_context: Some(true),
                                    sort_results: Some(false),
                                }
                            ]);
                            let response = client
                                .send::<OptionalContext<Vec<RpcKeyedAccount>>>(
                                    RpcRequest::GetProgramAccounts,
                                    params,
                                )
                                .await
                                .map_err(|e| {
                                    format!(
                                        "Failed to get program accounts for source: solana-rpc, \
                                         filter: {filter_id}, program: {program_id}: {e}"
                                    )
                                })?;
                            let OptionalContext::Context(response) = response else {
                                return Err(TaskStop::Failed(format!(
                                    "The RPC server sent no context slot for source: solana-rpc, \
                                     filter: {filter_id}, program: {program_id}"
                                )));
                            };

                            let accounts = response.value.into_iter().map(
                                |RpcKeyedAccount { pubkey, account }| -> Result<_, TaskStop> {
                                    let pubkey = Pubkey::from_str(&pubkey).map_err(|e| {
                                        format!(
                                            "Failed to parse pubkey {pubkey} for source: \
                                             solana-rpc, filter: {filter_id}: {e}"
                                        )
                                    })?;

                                    Ok((pubkey, account))
                                },
                            );

                            // `getProgramAccounts` already returns only this owner's accounts.
                            send_accounts(
                                &tx,
                                &filter_id,
                                &[],
                                &filters,
                                response.context.slot,
                                accounts,
                            )
                            .await
                        });
                    }
                },
                AccountQuery::Keys { keys, owners } => {
                    let tx = tx.clone();
                    let filter_id = filter_id.clone();
                    let client = client();

                    tasks_set.spawn(async move {
                        // One request at a time, so a long key list sends no burst of requests.
                        for chunk in keys.chunks(MAX_MULTIPLE_ACCOUNTS) {
                            let response = client
                                .get_multiple_ui_accounts_with_config(
                                    chunk,
                                    account_config(client.commitment()),
                                )
                                .await
                                .map_err(|e| {
                                    format!(
                                        "Failed to get accounts for source: solana-rpc, filter: \
                                         {filter_id}: {e}"
                                    )
                                })?;

                            // `zip` would silently drop the keys past a short reply.
                            if response.value.len() != chunk.len() {
                                return Err(TaskStop::Failed(format!(
                                    "The RPC server sent {} accounts for {} keys for source: \
                                     solana-rpc, filter: {filter_id}",
                                    response.value.len(),
                                    chunk.len()
                                )));
                            }

                            let accounts = chunk
                                .iter()
                                .copied()
                                .zip(response.value)
                                .filter_map(|(key, account)| Some(Ok((key, account?))));

                            send_accounts(
                                &tx,
                                &filter_id,
                                &owners,
                                &filters,
                                response.context.slot,
                                accounts,
                            )
                            .await?;
                        }

                        Ok::<(), TaskStop>(())
                    });
                },
            }
        }

        // A source `Err` is fatal and a dropped receiver takes no more updates, so the first stop
        // aborts the other tasks. The loop waits for them, so none sends after `connect` returns.
        let mut stop: Option<TaskStop> = None;

        while let Some(task_result) = tasks_set.join_next().await {
            let reason = match task_result {
                Ok(Ok(())) => continue,
                Ok(Err(TaskStop::ReceiverDropped)) => TaskStop::ReceiverDropped,
                Ok(Err(TaskStop::Failed(msg))) => {
                    tracing::error!(%msg, "Solana RPC source task failed");
                    TaskStop::Failed(msg)
                },
                // A cancel after the first stop comes from our own `abort_all`.
                Err(e) if e.is_cancelled() && stop.is_some() => continue,
                Err(e) => {
                    tracing::error!(err = %e, "Solana RPC source task panicked or was cancelled");
                    TaskStop::Failed(e.to_string())
                },
            };

            // A later failure or panic is only logged.
            if stop.is_none() {
                tasks_set.abort_all();
                stop = Some(reason);
            }
        }

        match stop {
            Some(TaskStop::ReceiverDropped) => Ok(SourceExitStatus::ReceiverDropped),
            Some(TaskStop::Failed(msg)) => Err(ShipsternError::Other(msg.into())),
            None => Ok(SourceExitStatus::Completed),
        }
    }
}

#[cfg(test)]
mod rpc_tests;

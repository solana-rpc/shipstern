use std::{str::FromStr, time::Duration};

use async_trait::async_trait;
use shipstern::{
    sources::{FromConfig, SourceContext, SourceExitStatus, SourceTrait},
    CommitmentLevel, Error as ShipsternError,
};
use solana_account_decoder_client_types::UiAccountEncoding;
use solana_client::{
    nonblocking::rpc_client::RpcClient,
    rpc_config::{RpcAccountInfoConfig, RpcProgramAccountsConfig},
    rpc_request::RpcRequest,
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

/// A `Source` that reads accounts with `getProgramAccounts`. A reply without a context slot
/// fails the run.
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

#[async_trait]
impl SourceTrait for SolanaAccountsRpcSource {
    async fn connect(&self, ctx: SourceContext) -> Result<SourceExitStatus, ShipsternError> {
        let SourceContext { filters, tx, .. } = ctx;
        let config = &self.config;

        let mut tasks_set = JoinSet::new();

        for (filter_id, prefilter) in &filters.parsers_filters {
            if let Some(account_prefilter) = &prefilter.account {
                for program in &account_prefilter.owners {
                    let program_id = Pubkey::new_from_array(program.0);
                    let config = config.clone();
                    let tx = tx.clone();
                    let filter_id = filter_id.clone();

                    let client = RpcClient::new_with_timeout_and_commitment(
                        config.endpoint.clone(),
                        Duration::from_secs(config.timeout),
                        self.get_commitment_config(),
                    );

                    tasks_set.spawn(async move {
                        // `get_program_ui_accounts_with_config` drops the context slot, so
                        // this calls `send` to keep it. The server sets it to the bank it read:
                        // https://github.com/anza-xyz/agave/blob/a203300045b405f86c9c84308b2eae76af69ac3b/rpc/src/rpc.rs#L606-L674
                        let account_config = RpcAccountInfoConfig {
                            encoding: Some(UiAccountEncoding::Base64),
                            data_slice: None,
                            // `send` does not add the client's commitment, as the helper did.
                            commitment: Some(client.commitment()),
                            min_context_slot: None,
                        };
                        let params =
                            serde_json::json!([program_id.to_string(), RpcProgramAccountsConfig {
                                filters: None,
                                account_config,
                                with_context: Some(true),
                                sort_results: Some(false),
                            }]);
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

                        let slot = response.context.slot;

                        for RpcKeyedAccount {
                            pubkey: acc_pubkey,
                            account,
                        } in response.value
                        {
                            let owner = Pubkey::from_str(&account.owner).map_err(|e| {
                                format!(
                                    "Failed to parse owner {} for source: solana-rpc, filter: \
                                     {filter_id}: {e}",
                                    account.owner
                                )
                            })?;

                            let Some(data) = account.data.decode() else {
                                return Err(TaskStop::Failed(format!(
                                    "Failed to decode account data for {acc_pubkey} from source: \
                                     solana-rpc, filter: {filter_id}"
                                )));
                            };

                            let acc_pubkey = Pubkey::from_str(&acc_pubkey).map_err(|e| {
                                format!(
                                    "Failed to parse pubkey {acc_pubkey} for source: solana-rpc, \
                                     filter: {filter_id}: {e}"
                                )
                            })?;

                            let update = SubscribeUpdate {
                                filters: vec![filter_id.clone()],
                                created_at: None,
                                update_oneof: Some(UpdateOneof::Account(SubscribeUpdateAccount {
                                    account: Some(SubscribeUpdateAccountInfo {
                                        pubkey: acc_pubkey.as_array().to_vec(),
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
                            };

                            if tx.send(Ok(update)).await.is_err() {
                                return Err(TaskStop::ReceiverDropped);
                            }
                        }

                        Ok::<(), TaskStop>(())
                    });
                }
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

use std::{str::FromStr, time::Duration};

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use shipstern::{
    sources::{FromConfig, SourceContext, SourceExitStatus, SourceTrait},
    CommitmentLevel, Error as ShipsternError,
};
use shipstern_core::{AccountFilter, AccountPrefilter, MemcmpData};
use solana_account_decoder_client_types::{UiAccount, UiAccountEncoding};
use solana_client::{
    nonblocking::rpc_client::RpcClient,
    rpc_config::{RpcAccountInfoConfig, RpcProgramAccountsConfig},
    rpc_filter::{Memcmp, MemcmpEncodedBytes, RpcFilterType},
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

/// A `Source` implementation for the Solana Accounts RPC API.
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
            let bytes = match data {
                // Raw bytes would serialize as a JSON array under "encoding": "bytes"; send base64.
                MemcmpData::Bytes(bytes) => MemcmpEncodedBytes::Base64(STANDARD.encode(bytes)),
                MemcmpData::Base58(text) => MemcmpEncodedBytes::Base58(text.clone()),
                MemcmpData::Base64(text) => MemcmpEncodedBytes::Base64(text.clone()),
            };

            Some(RpcFilterType::Memcmp(Memcmp::new(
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

/// Whether an account passes every filter, checked in the client. Accounts fetched by key
/// and the `Lamports` filter rely on it, since the server does not apply those.
fn passes_filters(filters: &[AccountFilter], data: &[u8], lamports: u64) -> bool {
    filters.iter().all(|filter| filter.matches(data, lamports))
}

/// The update for `account`, or `None` when it fails one of `filters`.
fn account_update(
    filter_id: &str,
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

    let Some(data) = account.data.decode() else {
        return Err(format!(
            "Failed to decode account data for {pubkey} from source: solana-rpc, filter: \
             {filter_id}"
        ));
    };

    if !passes_filters(filters, &data, account.lamports) {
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

/// Sends `accounts` that pass `filters` as updates for `filter_id`.
async fn send_accounts(
    tx: &tokio::sync::mpsc::Sender<Result<SubscribeUpdate, yellowstone_grpc_proto::tonic::Status>>,
    filter_id: &str,
    filters: &[AccountFilter],
    slot: u64,
    accounts: impl IntoIterator<Item = (Pubkey, UiAccount)>,
) -> Result<(), TaskStop> {
    for (pubkey, account) in accounts {
        let Some(update) = account_update(filter_id, filters, slot, &pubkey, account)? else {
            continue;
        };

        if tx.send(Ok(update)).await.is_err() {
            return Err(TaskStop::ReceiverDropped);
        }
    }

    Ok(())
}

/// How the source fetches the accounts of one prefilter. The gRPC server ANDs the fields of a
/// filter: with keys set, only those keys can match, and the owners narrow them further.
#[derive(Debug, PartialEq)]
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
        let keys = sorted_keys(
            prefilter
                .accounts
                .iter()
                .chain(prefilter.cuckoo_accounts.iter()),
        );
        let owners = sorted_keys(prefilter.owners.iter());

        if !keys.is_empty() {
            return Some(Self::Keys { keys, owners });
        }

        if owners.is_empty() {
            return None;
        }

        Some(Self::Owners(owners))
    }
}

fn sorted_keys<'a>(keys: impl Iterator<Item = &'a shipstern_core::Pubkey>) -> Vec<Pubkey> {
    keys.map(|key| Pubkey::new_from_array(key.0))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Whether an account fetched by key has an owner in `owners`; an empty list allows any owner.
fn owner_listed(owners: &[Pubkey], owner: &str) -> bool {
    owners.is_empty() || Pubkey::from_str(owner).is_ok_and(|owner| owners.contains(&owner))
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

            match query {
                AccountQuery::Owners(owners) => {
                    for program_id in owners {
                        let tx = tx.clone();
                        let filter_id = filter_id.clone();
                        let filters = account_prefilter.filters.clone();
                        let client = client();

                        tasks_set.spawn(async move {
                            let rpc_filters: Vec<_> =
                                filters.iter().filter_map(rpc_filter).collect();

                            // `get_program_ui_accounts_with_config` drops the context slot, so
                            // this calls `send` to keep it.
                            let params = serde_json::json!([
                                program_id.to_string(),
                                RpcProgramAccountsConfig {
                                    // With no RPC filter, send null and not an empty
                                    // list, as `RpcClient::get_program_accounts` does.
                                    filters: (!rpc_filters.is_empty()).then_some(rpc_filters),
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
                                         filter: {filter_id}: {e}"
                                    )
                                })?;
                            let OptionalContext::Context(response) = response else {
                                return Err(TaskStop::Failed(format!(
                                    "The RPC server sent no context slot for source: solana-rpc, \
                                     filter: {filter_id}"
                                )));
                            };

                            let accounts = response
                                .value
                                .into_iter()
                                .map(|RpcKeyedAccount { pubkey, account }| {
                                    let pubkey = Pubkey::from_str(&pubkey).map_err(|e| {
                                        format!(
                                            "Failed to parse pubkey {pubkey} for source: \
                                             solana-rpc, filter: {filter_id}: {e}"
                                        )
                                    })?;

                                    Ok((pubkey, account))
                                })
                                .collect::<Result<Vec<_>, String>>()?;

                            send_accounts(
                                &tx,
                                &filter_id,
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
                    let filters = account_prefilter.filters.clone();
                    let client = client();

                    tasks_set.spawn(async move {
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
                                .filter_map(|(key, account)| Some((key, account?)))
                                .filter(|(_, account)| owner_listed(&owners, &account.owner));

                            send_accounts(
                                &tx,
                                &filter_id,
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

        // One task runs per owner (owner-only prefilters) and one per keyed prefilter. The
        // runtime treats a source `Err` as fatal, so the first stop wins and aborts the
        // siblings. Updates already sent stay in the buffer.
        let mut stop: Option<TaskStop> = None;

        while let Some(task_result) = tasks_set.join_next().await {
            if stop.is_some() {
                continue;
            }

            let reason = match task_result {
                Ok(Ok(())) => continue,
                Ok(Err(TaskStop::ReceiverDropped)) => TaskStop::ReceiverDropped,
                Ok(Err(TaskStop::Failed(msg))) => {
                    tracing::error!(%msg, "Solana RPC source task failed");
                    TaskStop::Failed(msg)
                },
                Err(e) => {
                    tracing::error!(err = %e, "Solana RPC source task panicked or was cancelled");
                    TaskStop::Failed(e.to_string())
                },
            };

            tasks_set.abort_all();
            stop = Some(reason);
        }

        match stop {
            Some(TaskStop::ReceiverDropped) => Ok(SourceExitStatus::ReceiverDropped),
            Some(TaskStop::Failed(msg)) => Err(ShipsternError::Other(msg.into())),
            None => Ok(SourceExitStatus::Completed),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, time::Duration};

    use shipstern::{
        sources::{FromConfig, SourceContext, SourceExitStatus, SourceTrait},
        CommitmentLevel,
    };
    use shipstern_core::{Filters, Prefilter};
    use solana_pubkey::Pubkey;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::mpsc,
    };
    use yellowstone_grpc_proto::geyser::subscribe_update::UpdateOneof;

    use super::{SolanaAccountsRpcConfig, SolanaAccountsRpcSource};

    const OWNER_A: [u8; 32] = [1; 32];
    const OWNER_B: [u8; 32] = [2; 32];
    const CONTEXT_SLOT: u64 = 777;

    async fn read_request_body(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 1024];

        loop {
            let read = stream.read(&mut chunk).await.expect("read the request");
            assert_ne!(read, 0, "the client closed before the body");
            buf.extend_from_slice(&chunk[..read]);

            let text = String::from_utf8_lossy(&buf).into_owned();
            let Some((headers, body)) = text.split_once("\r\n\r\n") else {
                continue;
            };
            let length = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|value| value.trim().parse::<usize>().expect("content length"))
                })
                .expect("the request has a content length");

            if body.len() >= length {
                return body.to_string();
            }
        }
    }

    /// Serves JSON-RPC on localhost. `respond` takes the request body and returns the
    /// response body, or `None` to leave the request unanswered.
    async fn serve(respond: fn(&str) -> Option<String>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let endpoint = format!("http://{}", listener.local_addr().expect("local addr"));

        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.expect("accept");

                tokio::spawn(async move {
                    let body = read_request_body(&mut stream).await;
                    let Some(response) = respond(&body) else {
                        std::future::pending::<()>().await;
                        return;
                    };
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                         {}\r\nConnection: close\r\n\r\n{response}",
                        response.len()
                    );

                    stream.write_all(reply.as_bytes()).await.expect("write");
                });
            }
        });

        endpoint
    }

    fn program_accounts_reply() -> String {
        let account = Pubkey::new_from_array([3; 32]);
        let owner = Pubkey::new_from_array(OWNER_A);

        format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"context":{{"slot":{CONTEXT_SLOT}}},"value":[{{"pubkey":"{account}","account":{{"lamports":5,"data":["aGk=","base64"],"owner":"{owner}","executable":false,"rentEpoch":0,"space":2}}}}]}}}}"#
        )
    }

    /// The slot `getSlot` answers is far from `CONTEXT_SLOT`, so a stamp from it shows.
    fn answer_one_account(body: &str) -> Option<String> {
        if body.contains("getSlot") {
            return Some(r#"{"jsonrpc":"2.0","id":1,"result":5}"#.to_string());
        }

        Some(program_accounts_reply())
    }

    fn filters_for(owners: &[[u8; 32]]) -> Filters {
        Filters::new(
            owners
                .iter()
                .enumerate()
                .map(|(i, owner)| {
                    (
                        format!("filter-{i}"),
                        Prefilter::builder()
                            .account_owners([*owner])
                            .build()
                            .expect("account owner filter should build"),
                    )
                })
                .collect::<HashMap<_, _>>(),
        )
    }

    fn source_at(endpoint: String, timeout: u64) -> SolanaAccountsRpcSource {
        SolanaAccountsRpcSource::from_config(SolanaAccountsRpcConfig {
            endpoint,
            timeout,
            commitment_level: Some(CommitmentLevel::Confirmed),
        })
    }

    #[test]
    fn connect_reports_rpc_errors_instead_of_panicking() {
        let runtime = tokio::runtime::Runtime::new().expect("runtime should build");

        runtime.block_on(async {
            let source = source_at("http://127.0.0.1:9".to_string(), 1);
            let (tx, mut rx) = mpsc::channel(1);

            let result = source
                .connect(SourceContext::new(filters_for(&[OWNER_A]), tx))
                .await;

            let Err(shipstern::Error::Other(err)) = result else {
                panic!("expected a connect error, got {result:?}");
            };
            assert!(err
                .to_string()
                .contains("Failed to get program accounts for source: solana-rpc"));
            assert!(rx.try_recv().is_err());
        });
    }

    #[test]
    fn connect_with_multiple_filters_reports_one_error() {
        let runtime = tokio::runtime::Runtime::new().expect("runtime should build");

        runtime.block_on(async {
            let source = source_at("http://127.0.0.1:9".to_string(), 1);
            let (tx, mut rx) = mpsc::channel(1);

            let result = source
                .connect(SourceContext::new(filters_for(&[OWNER_A, OWNER_B]), tx))
                .await;

            let Err(shipstern::Error::Other(err)) = result else {
                panic!("expected a connect error, got {result:?}");
            };
            assert!(err
                .to_string()
                .contains("Failed to get program accounts for source: solana-rpc"));
            assert!(rx.try_recv().is_err());
        });
    }

    #[tokio::test]
    async fn accounts_carry_the_slot_of_the_response_context() {
        let endpoint = serve(answer_one_account).await;
        let (tx, mut rx) = mpsc::channel(4);

        let result = source_at(endpoint, 5)
            .connect(SourceContext::new(filters_for(&[OWNER_A]), tx))
            .await;

        assert!(
            matches!(result, Ok(SourceExitStatus::Completed)),
            "got {result:?}"
        );
        let update = rx
            .try_recv()
            .expect("one account update")
            .expect("no status");
        let Some(UpdateOneof::Account(account)) = update.update_oneof else {
            panic!("expected an account update, got {:?}", update.update_oneof);
        };
        assert_eq!(account.slot, CONTEXT_SLOT);
        assert_eq!(account.account.expect("account info").data, b"hi");
    }

    #[tokio::test]
    async fn a_closed_receiver_is_receiver_dropped() {
        let endpoint = serve(answer_one_account).await;
        let (tx, rx) = mpsc::channel(4);
        drop(rx);

        let result = source_at(endpoint, 5)
            .connect(SourceContext::new(filters_for(&[OWNER_A]), tx))
            .await;

        assert!(
            matches!(result, Ok(SourceExitStatus::ReceiverDropped)),
            "got {result:?}"
        );
    }

    /// A reply without the context slot fails the run, so no account gets a guessed slot.
    #[tokio::test]
    async fn a_reply_without_a_context_slot_is_an_error() {
        fn answer_without_context(_body: &str) -> Option<String> {
            Some(r#"{"jsonrpc":"2.0","id":1,"result":[]}"#.to_string())
        }

        let endpoint = serve(answer_without_context).await;
        let (tx, _rx) = mpsc::channel(4);

        let result = source_at(endpoint, 5)
            .connect(SourceContext::new(filters_for(&[OWNER_A]), tx))
            .await;

        let Err(shipstern::Error::Other(err)) = result else {
            panic!("expected a connect error, got {result:?}");
        };
        assert!(err.to_string().contains("no context slot"), "got {err}");
    }

    /// Owner A fails at once while owner B's request never gets an answer, so the run ends
    /// in time only if the first failure aborts B.
    #[tokio::test]
    async fn the_first_failure_aborts_the_other_owners() {
        fn fail_a_hang_b(body: &str) -> Option<String> {
            if body.contains(&Pubkey::new_from_array(OWNER_A).to_string()) {
                return Some(
                    r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"boom"}}"#
                        .to_string(),
                );
            }

            None
        }

        let endpoint = serve(fail_a_hang_b).await;
        let (tx, _rx) = mpsc::channel(4);
        let source = source_at(endpoint, 60);

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            source.connect(SourceContext::new(filters_for(&[OWNER_A, OWNER_B]), tx)),
        )
        .await
        .expect("the failing owner aborts the one that waits on the server");

        let Err(shipstern::Error::Other(err)) = result else {
            panic!("expected a connect error, got {result:?}");
        };
        assert!(err.to_string().contains("boom"), "got {err}");
    }

    fn filters_for_key(key: [u8; 32]) -> Filters {
        Filters::new(HashMap::from([(
            "keys".to_string(),
            Prefilter::builder()
                .accounts([key])
                .build()
                .expect("account key filter should build"),
        )]))
    }

    /// The reply is an error unless the request is `getMultipleAccounts` at the source's
    /// commitment.
    #[tokio::test]
    async fn keyed_accounts_carry_the_slot_of_the_response_context() {
        fn answer_keyed_account(body: &str) -> Option<String> {
            if !body.contains("getMultipleAccounts")
                || !body.contains(r#""commitment":"confirmed""#)
            {
                return Some(
                    r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"want getMultipleAccounts at confirmed"}}"#
                        .to_string(),
                );
            }

            let owner = Pubkey::new_from_array(OWNER_A);

            Some(format!(
                r#"{{"jsonrpc":"2.0","id":1,"result":{{"context":{{"slot":{CONTEXT_SLOT}}},"value":[{{"lamports":5,"data":["aGk=","base64"],"owner":"{owner}","executable":false,"rentEpoch":0,"space":2}}]}}}}"#
            ))
        }

        let endpoint = serve(answer_keyed_account).await;
        let (tx, mut rx) = mpsc::channel(4);

        let result = source_at(endpoint, 5)
            .connect(SourceContext::new(filters_for_key([3; 32]), tx))
            .await;

        assert!(
            matches!(result, Ok(SourceExitStatus::Completed)),
            "got {result:?}"
        );
        let update = rx
            .try_recv()
            .expect("one account update")
            .expect("no status");
        let Some(UpdateOneof::Account(account)) = update.update_oneof else {
            panic!("expected an account update, got {:?}", update.update_oneof);
        };
        assert_eq!(account.slot, CONTEXT_SLOT);
        assert_eq!(account.account.expect("account info").pubkey, [3; 32]);
    }

    #[tokio::test]
    async fn a_short_get_multiple_accounts_reply_is_an_error() {
        fn answer_no_accounts(_body: &str) -> Option<String> {
            Some(format!(
                r#"{{"jsonrpc":"2.0","id":1,"result":{{"context":{{"slot":{CONTEXT_SLOT}}},"value":[]}}}}"#
            ))
        }

        let endpoint = serve(answer_no_accounts).await;
        let (tx, _rx) = mpsc::channel(4);

        let result = source_at(endpoint, 5)
            .connect(SourceContext::new(filters_for_key([3; 32]), tx))
            .await;

        let Err(shipstern::Error::Other(err)) = result else {
            panic!("expected a connect error, got {result:?}");
        };
        assert!(
            err.to_string().contains("sent 0 accounts for 1 keys"),
            "got {err}"
        );
    }

    #[test]
    fn client_filters_match_the_server_rules() {
        use shipstern_core::AccountFilter;

        use super::passes_filters;

        let data = [7_u8, 8, 9, 10];

        assert!(passes_filters(&[], &data, 0));
        assert!(passes_filters(&[AccountFilter::DataSize(4)], &data, 0));

        // Filters are ANDed.
        assert!(!passes_filters(
            &[
                AccountFilter::DataSize(4),
                AccountFilter::TokenAccountState(true)
            ],
            &data,
            0
        ));
    }

    #[test]
    fn keys_with_owners_fetch_only_the_keys_and_keep_listed_owners() {
        use super::{owner_listed, AccountQuery};

        let key = [1_u8; 32];
        let owner = [2_u8; 32];
        let other = solana_pubkey::Pubkey::new_from_array([3; 32]);
        let account = |prefilter: Prefilter| prefilter.account.expect("account prefilter");

        let both = account(
            Prefilter::builder()
                .accounts([key])
                .account_owners([owner])
                .build()
                .unwrap(),
        );
        let Some(AccountQuery::Keys { keys, owners }) = AccountQuery::new(&both) else {
            panic!("keys and owners should fetch only the keys");
        };
        assert_eq!(keys, vec![solana_pubkey::Pubkey::new_from_array(key)]);
        assert!(owner_listed(
            &owners,
            &solana_pubkey::Pubkey::new_from_array(owner).to_string()
        ));
        assert!(!owner_listed(&owners, &other.to_string()));

        let only_keys = account(Prefilter::builder().accounts([key]).build().unwrap());
        let Some(AccountQuery::Keys { owners, .. }) = AccountQuery::new(&only_keys) else {
            panic!("keys should fetch the keys");
        };
        assert!(owner_listed(&owners, &other.to_string()), "any owner");

        let only_cuckoo = account(Prefilter::builder().account_cuckoo([key]).build().unwrap());
        assert_eq!(
            AccountQuery::new(&only_cuckoo),
            Some(AccountQuery::Keys {
                keys: vec![solana_pubkey::Pubkey::new_from_array(key)],
                owners: Vec::new(),
            })
        );

        let only_owners = account(
            Prefilter::builder()
                .account_owners([owner])
                .build()
                .unwrap(),
        );
        assert_eq!(
            AccountQuery::new(&only_owners),
            Some(AccountQuery::Owners(vec![
                solana_pubkey::Pubkey::new_from_array(owner)
            ]))
        );
    }

    #[test]
    fn prefilters_without_keys_or_owners_have_no_query() {
        use shipstern_core::AccountFilter;

        use super::AccountQuery;

        let only_filters = Prefilter::builder()
            .account_filters([AccountFilter::DataSize(165)])
            .build()
            .unwrap();
        let every_account = Prefilter::builder().accounts_include_all().build().unwrap();

        for prefilter in [only_filters, every_account] {
            let account = prefilter.account.expect("account prefilter");
            assert_eq!(AccountQuery::new(&account), None);
        }
    }

    /// The reply is an error unless `getProgramAccounts` carries the data size and the memcmp
    /// bytes as base64. `Lamports` has no RPC form, and a matching account still arrives.
    #[tokio::test]
    async fn data_filters_go_to_the_server_with_memcmp_bytes_as_base64() {
        use shipstern_core::{AccountFilter, LamportsCmp, MemcmpData};

        fn answer_filtered(body: &str) -> Option<String> {
            if !body.contains(r#"{"dataSize":2}"#) || !body.contains(r#""bytes":"aGk=""#) {
                return Some(
                    r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"want the data filters"}}"#
                        .to_string(),
                );
            }

            Some(program_accounts_reply())
        }

        let endpoint = serve(answer_filtered).await;
        let (tx, mut rx) = mpsc::channel(4);
        let filters = Filters::new(HashMap::from([(
            "filtered".to_string(),
            Prefilter::builder()
                .account_owners([OWNER_A])
                .account_filters([
                    AccountFilter::DataSize(2),
                    AccountFilter::Memcmp {
                        offset: 0,
                        data: MemcmpData::Bytes(b"hi".to_vec()),
                    },
                    AccountFilter::Lamports(LamportsCmp::Eq(5)),
                ])
                .build()
                .expect("owner and data filters should build"),
        )]));

        let result = source_at(endpoint, 5)
            .connect(SourceContext::new(filters, tx))
            .await;

        assert!(
            matches!(result, Ok(SourceExitStatus::Completed)),
            "got {result:?}"
        );
        assert!(
            matches!(rx.try_recv(), Ok(Ok(_))),
            "the account passes every filter"
        );
    }
}

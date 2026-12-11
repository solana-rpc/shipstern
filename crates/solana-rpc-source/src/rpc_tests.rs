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

/// One `getProgramAccounts` entry for the account `[3; 32]` with data "hi".
fn account_entry(owner: &str) -> String {
    let account = Pubkey::new_from_array([3; 32]);

    format!(
        r#"{{"pubkey":"{account}","account":{{"lamports":5,"data":["aGk=","base64"],"owner":"{owner}","executable":false,"rentEpoch":0,"space":2}}}}"#
    )
}

fn reply_at_context_slot(entries: &[String]) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":1,"result":{{"context":{{"slot":{CONTEXT_SLOT}}},"value":[{}]}}}}"#,
        entries.join(",")
    )
}

fn program_accounts_reply() -> String {
    reply_at_context_slot(&[account_entry(&Pubkey::new_from_array(OWNER_A).to_string())])
}

/// Replies with an error unless the request sets `confirmed`, the source's commitment. As on
/// Agave, the reply has a context slot only when the request sets `withContext`.
fn answer_one_account(body: &str) -> Option<String> {
    if !body.contains(r#""commitment":"confirmed""#) {
        return Some(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"want confirmed"}}"#
                .to_string(),
        );
    }

    if !body.contains(r#""withContext":true"#) {
        return Some(r#"{"jsonrpc":"2.0","id":1,"result":[]}"#.to_string());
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
        let err = err.to_string();
        assert!(
            err.starts_with("Failed to get program accounts for source: solana-rpc"),
            "got {err}"
        );
        assert_eq!(
            err.matches("Failed to get program accounts").count(),
            1,
            "one task's error: {err}"
        );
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
    assert_eq!(
        update.filters,
        ["filter-0"],
        "the runtime routes by filter id"
    );
    let Some(UpdateOneof::Account(account)) = update.update_oneof else {
        panic!("expected an account update, got {:?}", update.update_oneof);
    };

    let info = account.account.expect("account info");
    assert_eq!(account.slot, CONTEXT_SLOT);
    assert_eq!(info.pubkey, [3; 32]);
    assert_eq!(info.owner, OWNER_A);
    assert_eq!(info.data, b"hi");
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
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"boom"}}"#.to_string(),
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

/// Owner A fails on a bad owner. Then owner B, blocked on a full channel, ends with
/// `ReceiverDropped`. `connect` reads both stops only after both tasks end, and the first
/// must set the result. This relies on tokio's `join_next` returning tasks in the order they
/// ended, which tokio 1.54 does but does not document.
#[tokio::test]
async fn the_first_stop_sets_the_result() {
    fn bad_owner_for_a(body: &str) -> Option<String> {
        let owner = if body.contains(&Pubkey::new_from_array(OWNER_A).to_string()) {
            "bad".to_string()
        } else {
            Pubkey::new_from_array(OWNER_B).to_string()
        };
        let entry = account_entry(&owner);

        Some(reply_at_context_slot(&[entry.clone(), entry]))
    }

    async fn wait_for_senders<T>(senders: &mpsc::WeakSender<T>, count: usize) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while senders.strong_count() > count {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the tasks end");
    }

    let endpoint = serve(bad_owner_for_a).await;
    let (tx, rx) = mpsc::channel(1);
    let senders = tx.downgrade();
    let source = source_at(endpoint, 5);
    let mut connect =
        std::pin::pin!(source.connect(SourceContext::new(filters_for(&[OWNER_A, OWNER_B]), tx)));

    // The first poll spawns the tasks. `connect` keeps one sender and each task one more.
    let first = std::future::poll_fn(|cx| std::task::Poll::Ready(connect.as_mut().poll(cx))).await;
    assert!(first.is_pending());

    wait_for_senders(&senders, 2).await;
    drop(rx);
    wait_for_senders(&senders, 1).await;

    let result = connect.await;
    let Err(shipstern::Error::Other(err)) = result else {
        panic!("expected owner A's failure, got {result:?}");
    };
    assert!(
        err.to_string().contains("Failed to parse owner bad"),
        "got {err}"
    );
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

#[tokio::test]
async fn a_get_multiple_accounts_reply_with_the_wrong_count_is_an_error() {
    fn answer_no_accounts(_body: &str) -> Option<String> {
        Some(format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"context":{{"slot":{CONTEXT_SLOT}}},"value":[]}}}}"#
        ))
    }

    fn answer_two_accounts(_body: &str) -> Option<String> {
        let owner = Pubkey::new_from_array(OWNER_A);
        let entry = format!(
            r#"{{"lamports":5,"data":["aGk=","base64"],"owner":"{owner}","executable":false,"rentEpoch":0,"space":2}}"#
        );

        Some(format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"context":{{"slot":{CONTEXT_SLOT}}},"value":[{entry},{entry}]}}}}"#
        ))
    }

    for (answer, want) in [
        (
            answer_no_accounts as fn(&str) -> Option<String>,
            "sent 0 accounts for 1 keys",
        ),
        (answer_two_accounts, "sent 2 accounts for 1 keys"),
    ] {
        let endpoint = serve(answer).await;
        let (tx, _rx) = mpsc::channel(4);

        let result = source_at(endpoint, 5)
            .connect(SourceContext::new(filters_for_key([3; 32]), tx))
            .await;

        let Err(shipstern::Error::Other(err)) = result else {
            panic!("expected a connect error, got {result:?}");
        };
        assert!(err.to_string().contains(want), "got {err}");
    }
}

/// Keyed accounts get no server filter, so the client checks the owners and the filters. The
/// reply for each key depends on its first byte, since the key order is random. Key 3 is also a
/// cuckoo key, so it must arrive once.
#[tokio::test]
async fn keyed_accounts_must_match_the_owners_and_filters() {
    use shipstern_core::{AccountFilter, LamportsCmp};

    fn answer_by_key(body: &str) -> Option<String> {
        let request: serde_json::Value = serde_json::from_str(body).expect("JSON request");
        let entries: Vec<String> = request["params"][0]
            .as_array()
            .expect("a key list")
            .iter()
            .map(|key| {
                let key: Pubkey = key.as_str().expect("a key").parse().expect("a base58 key");
                let owner_a = Pubkey::new_from_array(OWNER_A).to_string();
                let (owner, lamports, data) = match key.to_bytes()[0] {
                    3 | 8 => (owner_a, 6, "aGk="),
                    4 => (Pubkey::new_from_array(OWNER_B).to_string(), 6, "aGk="),
                    5 => (owner_a, 5, "aGk="),
                    7 => (owner_a, 6, "aA=="),
                    _ => ("bad".to_string(), 6, "aGk="),
                };

                format!(
                    r#"{{"lamports":{lamports},"data":["{data}","base64"],"owner":"{owner}","executable":false,"rentEpoch":0,"space":2}}"#
                )
            })
            .collect();

        Some(format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"context":{{"slot":{CONTEXT_SLOT}}},"value":[{}]}}}}"#,
            entries.join(",")
        ))
    }

    fn keyed(keys: impl IntoIterator<Item = [u8; 32]>) -> Filters {
        Filters::new(HashMap::from([(
            "keyed".to_string(),
            Prefilter::builder()
                .accounts(keys)
                .account_cuckoo([[8; 32], [3; 32]])
                .account_owners([OWNER_A])
                .account_filters([
                    AccountFilter::Lamports(LamportsCmp::Gt(5)),
                    AccountFilter::DataSize(2),
                ])
                .build()
                .expect("keyed filter should build"),
        )]))
    }

    let endpoint = serve(answer_by_key).await;
    let source = source_at(endpoint, 5);
    let (tx, mut rx) = mpsc::channel(8);

    let result = source
        .connect(SourceContext::new(
            keyed([[3; 32], [4; 32], [5; 32], [7; 32]]),
            tx,
        ))
        .await;

    assert!(
        matches!(result, Ok(SourceExitStatus::Completed)),
        "got {result:?}"
    );
    let mut keys = Vec::new();
    while let Ok(update) = rx.try_recv() {
        let Some(UpdateOneof::Account(account)) = update.expect("no status").update_oneof else {
            panic!("expected an account update");
        };
        keys.push(account.account.expect("account info").pubkey);
    }
    keys.sort();
    assert_eq!(
        keys,
        vec![vec![3; 32], vec![8; 32]],
        "only the accounts that pass, cuckoo key included"
    );

    // An owner that does not parse fails the run, even though owners are set.
    let (tx, _rx) = mpsc::channel(8);
    let result = source
        .connect(SourceContext::new(keyed([[6; 32]]), tx))
        .await;

    let Err(shipstern::Error::Other(err)) = result else {
        panic!("expected a connect error, got {result:?}");
    };
    assert!(
        err.to_string().contains("Failed to parse owner bad"),
        "got {err}"
    );
}

/// 101 keys need two `getMultipleAccounts` calls, of 100 keys and 1 key, in any key order. A reply
/// has one entry per key, `null` first when it has 100, and its context slot is 700 + key count.
#[tokio::test]
async fn keys_past_one_chunk_fetch_every_chunk() {
    fn answer_per_key(body: &str) -> Option<String> {
        let request: serde_json::Value = serde_json::from_str(body).expect("JSON request");
        let keys = request["params"][0].as_array().expect("a key list");
        let owner = Pubkey::new_from_array(OWNER_A);
        let entries: Vec<String> = (0..keys.len())
            .map(|i| {
                if i == 0 && keys.len() > 1 {
                    return "null".to_string();
                }

                format!(
                    r#"{{"lamports":5,"data":["aGk=","base64"],"owner":"{owner}","executable":false,"rentEpoch":0,"space":2}}"#
                )
            })
            .collect();

        Some(format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"context":{{"slot":{}}},"value":[{}]}}}}"#,
            700 + keys.len(),
            entries.join(",")
        ))
    }

    let endpoint = serve(answer_per_key).await;
    let (tx, mut rx) = mpsc::channel(128);
    let filters = Filters::new(HashMap::from([(
        "keys".to_string(),
        Prefilter::builder()
            .accounts((1..=101_u8).map(|i| [i; 32]))
            .build()
            .expect("account key filter should build"),
    )]));

    let result = source_at(endpoint, 5)
        .connect(SourceContext::new(filters, tx))
        .await;

    assert!(
        matches!(result, Ok(SourceExitStatus::Completed)),
        "got {result:?}"
    );
    let mut slots = Vec::new();
    while let Ok(update) = rx.try_recv() {
        let Some(UpdateOneof::Account(account)) = update.expect("no status").update_oneof else {
            panic!("expected an account update");
        };
        slots.push(account.slot);
    }
    assert_eq!(slots.len(), 100, "every key but the null one");
    assert!(
        slots.contains(&800) && slots.contains(&701),
        "both chunks: {slots:?}"
    );
}

/// The reply is an error unless `getProgramAccounts` carries the data size, and the memcmp offset
/// and bytes as base58, decoded from base64 text. The mock does not filter, so the client must
/// drop the first account, which has 1 byte, and send the next.
#[tokio::test]
async fn data_filters_go_to_the_server_with_memcmp_bytes_as_base58() {
    use shipstern_core::{AccountFilter, LamportsCmp, MemcmpData};

    fn answer_filtered(body: &str) -> Option<String> {
        if !body.contains(r#"{"dataSize":2}"#)
            || !body.contains(r#""offset":1"#)
            || !body.contains(r#""bytes":"2p""#)
        {
            return Some(
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"want the data filters"}}"#
                    .to_string(),
            );
        }

        let owner = Pubkey::new_from_array(OWNER_A);
        let short = format!(
            r#"{{"pubkey":"{}","account":{{"lamports":5,"data":["aQ==","base64"],"owner":"{owner}","executable":false,"rentEpoch":0,"space":1}}}}"#,
            Pubkey::new_from_array([4; 32])
        );

        Some(reply_at_context_slot(&[
            short,
            account_entry(&owner.to_string()),
        ]))
    }

    let endpoint = serve(answer_filtered).await;
    let (tx, mut rx) = mpsc::channel(4);
    let filters = Filters::new(HashMap::from([(
        "filtered".to_string(),
        Prefilter::builder()
            .account_owners([OWNER_A])
            // `false` matches, since RPC accounts carry no signature.
            .account_nonempty_txn_signature(false)
            .account_filters([
                AccountFilter::DataSize(2),
                AccountFilter::Memcmp {
                    offset: 1,
                    data: MemcmpData::Base64("aQ==".to_string()),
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
    assert!(rx.try_recv().is_err(), "the 1-byte account fails");
}

/// `Lamports` has no RPC form, so on the owner path only the client check drops this account. A
/// prefilter that requires a signature gets nothing, since RPC accounts carry none.
#[tokio::test]
async fn owner_accounts_must_pass_the_client_filters() {
    use shipstern_core::{AccountFilter, LamportsCmp};

    let endpoint = serve(answer_one_account).await;
    let (tx, mut rx) = mpsc::channel(4);
    let filters = Filters::new(HashMap::from([
        (
            "f".to_string(),
            Prefilter::builder()
                .account_owners([OWNER_A])
                .account_filters([AccountFilter::Lamports(LamportsCmp::Gt(5))])
                .build()
                .expect("owner and lamports filter should build"),
        ),
        (
            "signed".to_string(),
            Prefilter::builder()
                .account_owners([OWNER_A])
                .account_nonempty_txn_signature(true)
                .build()
                .expect("owner and signature filter should build"),
        ),
    ]));

    let result = source_at(endpoint, 5)
        .connect(SourceContext::new(filters, tx))
        .await;

    assert!(
        matches!(result, Ok(SourceExitStatus::Completed)),
        "got {result:?}"
    );
    assert!(
        rx.try_recv().is_err(),
        "lamports 5 fails Gt(5), and no signature"
    );
}

#[test]
fn token_account_state_goes_to_the_server() {
    use shipstern_core::AccountFilter;
    use solana_client::rpc_filter::RpcFilterType;

    assert_eq!(
        super::rpc_filter(&AccountFilter::TokenAccountState(true)),
        Some(RpcFilterType::TokenAccountState)
    );
}

/// The first entry of the reply is `null`, and each other account carries lamports equal to the
/// first byte of its key, so a shifted pairing shows in any key order.
#[tokio::test]
async fn a_null_entry_keeps_the_key_pairing() {
    fn answer_by_first_byte(body: &str) -> Option<String> {
        let request: serde_json::Value = serde_json::from_str(body).expect("JSON request");
        let owner = Pubkey::new_from_array(OWNER_A);
        let entries: Vec<String> = request["params"][0]
            .as_array()
            .expect("a key list")
            .iter()
            .enumerate()
            .map(|(i, key)| {
                if i == 0 {
                    return "null".to_string();
                }

                let key: Pubkey = key.as_str().expect("base58 key").parse().expect("key");
                let first = key.to_bytes()[0];
                format!(
                    r#"{{"lamports":{first},"data":["aGk=","base64"],"owner":"{owner}","executable":false,"rentEpoch":0,"space":2}}"#
                )
            })
            .collect();

        Some(format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"context":{{"slot":{CONTEXT_SLOT}}},"value":[{}]}}}}"#,
            entries.join(",")
        ))
    }

    let endpoint = serve(answer_by_first_byte).await;
    let (tx, mut rx) = mpsc::channel(8);
    let filters = Filters::new(HashMap::from([(
        "keys".to_string(),
        Prefilter::builder()
            .accounts([[1_u8; 32], [2; 32], [3; 32]])
            .build()
            .expect("account key filter should build"),
    )]));

    let result = source_at(endpoint, 5)
        .connect(SourceContext::new(filters, tx))
        .await;

    assert!(
        matches!(result, Ok(SourceExitStatus::Completed)),
        "got {result:?}"
    );
    let mut seen = Vec::new();
    while let Ok(update) = rx.try_recv() {
        let Some(UpdateOneof::Account(account)) = update.expect("no status").update_oneof else {
            panic!("expected an account update");
        };
        let info = account.account.expect("account info");
        seen.push((info.pubkey[0], info.lamports));
    }
    assert_eq!(seen.len(), 2, "every key but the null one: {seen:?}");
    assert!(
        seen.iter()
            .all(|&(key, lamports)| u64::from(key) == lamports),
        "each key keeps its own account: {seen:?}"
    );
}

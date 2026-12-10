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

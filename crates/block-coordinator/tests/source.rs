//! `CoordinatorSource` against a local Geyser server: what it forwards to the
//! coordinator and the runtime, and how it stops.

use std::{
    collections::HashMap,
    net::SocketAddr,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, PoisonError,
    },
    time::Duration,
};

use futures_util::{stream, Stream, StreamExt};
use shipstern::sources::{FromConfig, SourceContext, SourceExitStatus, SourceTrait};
use shipstern_block_coordinator::{CoordinatorInput, CoordinatorSource, CoordinatorSourceConfig};
use shipstern_core::Filters;
use shipstern_yellowstone_grpc_source::YellowstoneGrpcConfig;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        tcp::{OwnedReadHalf, OwnedWriteHalf},
        TcpListener, TcpStream,
    },
    sync::mpsc,
};
use yellowstone_grpc_proto::{
    geyser::{geyser_server::Geyser, subscribe_update::UpdateOneof, *},
    tonic::{self, Request, Response, Status, Streaming},
};

type Responses<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

/// Sends `updates` on every subscription and then ends the stream. It records each
/// subscribe request, so a test sees what the source asked for and how often.
#[derive(Clone)]
struct Server {
    updates: Vec<SubscribeUpdate>,
    /// Keep the stream open after `updates`.
    hold_open: bool,
    requests: Arc<Mutex<Vec<SubscribeRequest>>>,
}

#[tonic::async_trait]
impl Geyser for Server {
    type SubscribeDeshredStream = Responses<SubscribeUpdateDeshred>;
    type SubscribeGossipStream = Responses<SubscribeUpdateGossip>;
    type SubscribeStream = Responses<SubscribeUpdate>;

    async fn subscribe(
        &self,
        request: Request<Streaming<SubscribeRequest>>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        let request = request.into_inner().message().await?.unwrap();
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);

        let updates = stream::iter(self.updates.clone().into_iter().map(Ok));
        if self.hold_open {
            return Ok(Response::new(Box::pin(updates.chain(stream::pending()))));
        }

        Ok(Response::new(Box::pin(updates)))
    }

    async fn subscribe_deshred(
        &self,
        _: Request<Streaming<SubscribeDeshredRequest>>,
    ) -> Result<Response<Self::SubscribeDeshredStream>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn subscribe_gossip(
        &self,
        _: Request<SubscribeGossipRequest>,
    ) -> Result<Response<Self::SubscribeGossipStream>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn subscribe_replay_info(
        &self,
        _: Request<SubscribeReplayInfoRequest>,
    ) -> Result<Response<SubscribeReplayInfoResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn ping(&self, _: Request<PingRequest>) -> Result<Response<PongResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn get_latest_blockhash(
        &self,
        _: Request<GetLatestBlockhashRequest>,
    ) -> Result<Response<GetLatestBlockhashResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn get_block_height(
        &self,
        _: Request<GetBlockHeightRequest>,
    ) -> Result<Response<GetBlockHeightResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn get_slot(
        &self,
        _: Request<GetSlotRequest>,
    ) -> Result<Response<GetSlotResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn is_blockhash_valid(
        &self,
        _: Request<IsBlockhashValidRequest>,
    ) -> Result<Response<IsBlockhashValidResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn get_version(
        &self,
        _: Request<GetVersionRequest>,
    ) -> Result<Response<GetVersionResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
}

/// What one run of the source did.
struct Run {
    exit: Result<SourceExitStatus, shipstern::Error>,
    requests: Vec<SubscribeRequest>,
    /// The geyser updates forwarded to the coordinator.
    coordinator: Vec<SubscribeUpdate>,
    /// Everything sent to the runtime.
    runtime: Vec<Result<SubscribeUpdate, Status>>,
}

/// Run a `CoordinatorSource` against a server that sends `updates` and then ends the
/// stream. `configure` adjusts the gRPC config, whose endpoint is the server.
async fn run(
    configure: impl FnOnce(&mut YellowstoneGrpcConfig),
    updates: Vec<SubscribeUpdate>,
) -> Run {
    let _ = rustls::crypto::ring::default_provider().install_default();

    tokio::time::timeout(Duration::from_secs(10), async {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (address, server) = serve(Server {
            updates,
            hold_open: false,
            requests: Arc::clone(&requests),
        })
        .await;

        let (coordinator_tx, mut coordinator_rx) = mpsc::channel(64);
        let source = source(address, configure, coordinator_tx);
        let (tx, mut rx) = mpsc::channel(64);

        let exit = source
            .connect(SourceContext::new(Filters::new(HashMap::new()), tx))
            .await;

        // The source holds the coordinator sender, so the channel closes with it.
        drop(source);
        server.abort();

        let mut coordinator = Vec::new();
        while let Some(input) = coordinator_rx.recv().await {
            if let CoordinatorInput::GeyserUpdate(update) = input {
                coordinator.push(*update);
            }
        }

        let mut runtime = Vec::new();
        while let Some(update) = rx.recv().await {
            runtime.push(update);
        }

        let requests = requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();

        Run {
            exit,
            requests,
            coordinator,
            runtime,
        }
    })
    .await
    .expect("the source run timed out")
}

/// Serve `service` on a local port.
async fn serve(service: Server) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let incoming = stream::unfold(listener, |listener| async {
        Some((listener.accept().await.map(|(socket, _)| socket), listener))
    });
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(geyser_server::GeyserServer::new(service))
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });

    (address, server)
}

/// A `CoordinatorSource` for the server at `address`. `configure` adjusts the gRPC config.
fn source(
    address: SocketAddr,
    configure: impl FnOnce(&mut YellowstoneGrpcConfig),
    coordinator_tx: mpsc::Sender<CoordinatorInput>,
) -> CoordinatorSource {
    let mut grpc = YellowstoneGrpcConfig {
        endpoint: format!("http://{address}"),
        x_token: None,
        timeout: 3,
        commitment_level: None,
        from_slot: None,
        accounts_data_slice: Vec::new(),
        max_decoding_message_size: None,
        accept_compression: None,
        auto_reconnect: false,
        reconnect_max_retries: None,
    };
    configure(&mut grpc);

    CoordinatorSource::from_config(CoordinatorSourceConfig {
        source: grpc,
        source_label: None,
        stream_idle_warn_secs: 0,
        coordinator_input_tx: Some(coordinator_tx),
        fixture_path: None,
        fixture_slots: None,
    })
}

/// Copies bytes until `frozen` is set. Then it passes nothing and keeps the socket open, as a
/// half-open connection does.
async fn proxy(mut from: OwnedReadHalf, mut to: OwnedWriteHalf, frozen: Arc<AtomicBool>) {
    let mut buf = vec![0; 16 * 1024];
    while let Ok(n @ 1..) = from.read(&mut buf).await {
        if frozen.load(Ordering::SeqCst) || to.write_all(&buf[..n]).await.is_err() {
            break;
        }
    }

    std::future::pending::<()>().await;
}

fn slot_status(slot: u64, status: i32, bank_id: Option<u64>) -> SubscribeUpdate {
    SubscribeUpdate {
        update_oneof: Some(UpdateOneof::Slot(SubscribeUpdateSlot {
            slot,
            parent: Some(slot - 1),
            status,
            bank_id,
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// The slot and status of each slot update forwarded to the coordinator.
fn forwarded_statuses(run: &Run) -> Vec<(u64, i32)> {
    run.coordinator
        .iter()
        .filter_map(|update| match &update.update_oneof {
            Some(UpdateOneof::Slot(slot)) => Some((slot.slot, slot.status)),
            _ => None,
        })
        .collect()
}

/// A status this proto does not know, from a newer server, is skipped. It must not stop
/// the source as a status with no bank ID, and it must not reach the block machine, which
/// would read it as processed.
#[tokio::test]
async fn unknown_slot_status_is_skipped() {
    const UNKNOWN: i32 = 99;
    assert!(SlotStatus::try_from(UNKNOWN).is_err());

    let created = SlotStatus::SlotCreatedBank as i32;
    let run = run(|_| {}, vec![
        slot_status(42, UNKNOWN, None),
        slot_status(42, UNKNOWN, Some(7)),
        slot_status(42, created, Some(7)),
    ])
    .await;

    assert!(
        matches!(run.exit, Ok(SourceExitStatus::StreamEnded)),
        "the source must run to the end of the stream, got {:?}",
        run.exit
    );
    assert_eq!(forwarded_statuses(&run), [(42, created)]);
    assert!(run.runtime.is_empty());
}

/// An UpdateParent is the only notice that a bank was cleared, and the coordinator
/// releases that bank's records on it. The source asks for it and forwards it as is.
#[tokio::test]
async fn entry_update_parent_reaches_the_coordinator() {
    let cleared = SubscribeUpdateEntryUpdateParent {
        slot: 42,
        cleared_bank_id: 7,
        parent_slot: 40,
        parent_block_id: vec![1; 32],
    };
    let run = run(|_| {}, vec![SubscribeUpdate {
        update_oneof: Some(UpdateOneof::EntryUpdateParent(cleared.clone())),
        ..Default::default()
    }])
    .await;

    assert!(
        matches!(run.exit, Ok(SourceExitStatus::StreamEnded)),
        "got {:?}",
        run.exit
    );

    let [request] = run.requests.as_slice() else {
        panic!("expected one subscription, got {}", run.requests.len());
    };
    assert_eq!(
        request.entry["coordinator"].include_update_parent,
        Some(true)
    );

    let forwarded: Vec<_> = run
        .coordinator
        .iter()
        .filter_map(|update| match &update.update_oneof {
            Some(UpdateOneof::EntryUpdateParent(parent)) => Some(parent.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(forwarded, [cleared]);
    assert!(run.runtime.is_empty(), "no runtime pipeline takes it");
}

/// A half-open connection sends no error and no data, so only the HTTP/2 keepalive ends the
/// run.
#[tokio::test]
async fn a_half_open_connection_ends_the_run() {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let created = SlotStatus::SlotCreatedBank as i32;
    let (server, _) = serve(Server {
        updates: vec![slot_status(42, created, Some(7))],
        hold_open: true,
        requests: Arc::default(),
    })
    .await;

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = proxy_listener.local_addr().unwrap();
    let frozen = Arc::new(AtomicBool::new(false));
    tokio::spawn({
        let frozen = Arc::clone(&frozen);
        async move {
            let (client, _) = proxy_listener.accept().await.unwrap();
            let (client_read, client_write) = client.into_split();
            let (server_read, server_write) =
                TcpStream::connect(server).await.unwrap().into_split();
            tokio::spawn(proxy(client_read, server_write, Arc::clone(&frozen)));
            proxy(server_read, client_write, frozen).await;
        }
    });

    let (coordinator_tx, mut coordinator_rx) = mpsc::channel(64);
    let source = source(address, |_| {}, coordinator_tx);
    let (tx, _rx) = mpsc::channel(64);
    let mut connect =
        Box::pin(source.connect(SourceContext::new(Filters::new(HashMap::new()), tx)));

    tokio::select! {
        update = coordinator_rx.recv() => assert!(update.is_some()),
        exit = &mut connect => panic!("the run ended before the stream was live: {exit:?}"),
    }
    frozen.store(true, Ordering::SeqCst);
    // Real time until the stream is live. Then the paused clock skips the idle waits.
    tokio::time::pause();
    let frozen_at = tokio::time::Instant::now();

    // The ping goes after 10 idle seconds and gets 10 s to answer, so the run ends at about 20 s.
    let exit = tokio::time::timeout(Duration::from_secs(21), connect)
        .await
        .expect("the run still waits on a half-open connection");
    let waited = frozen_at.elapsed();

    assert!(
        matches!(exit, Ok(SourceExitStatus::StreamError { .. })),
        "got {exit:?}"
    );
    assert!(
        waited >= Duration::from_secs(19),
        "the run ended after {waited:?}"
    );
}

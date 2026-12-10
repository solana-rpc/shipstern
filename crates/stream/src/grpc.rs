use std::{collections::HashMap, future::Future, pin::Pin, task::Poll};

use futures_util::StreamExt;
use shipstern::{stop, Handler, HandlerResult};
use shipstern_core::Pubkey;
use shipstern_proto::{
    prost::{Message, Name},
    prost_types::Any,
    stream::{
        self,
        program_streams_server::{ProgramStreams, ProgramStreamsServer},
        SubscribeManyRequest, SubscribeRequest, SubscribeUpdate,
    },
    tonic::{self, transport, Request, Response, Status},
    tonic_reflection,
};
use tokio::{
    sync::broadcast,
    task::{JoinError, JoinHandle},
};
use tokio_stream::wrappers::{errors::BroadcastStreamRecvError, BroadcastStream};

use super::config::GrpcConfig;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("gRPC transport error")]
    Transport(#[from] transport::Error),
    #[error("Server task panicked")]
    Panic(#[from] JoinError),
    #[error("gRPC reflection service error")]
    Reflection(#[from] tonic_reflection::server::Error),
}

#[derive(Debug)]
pub struct GrpcHandler(pub(super) broadcast::Sender<Any>);

impl<T: Message + Name + Sync, R: Sync> Handler<T, R> for GrpcHandler {
    async fn handle(&self, value: &T, _raw: &R) -> HandlerResult<()> {
        // The send fails when no client is connected. That is not an error.
        self.0.send(Any::from_msg(value)?).ok();
        Ok(())
    }
}

pub type WeakSender = broadcast::WeakSender<Any>;
pub type Channels<V = Box<[WeakSender]>> = HashMap<Pubkey, V>;

pub(super) struct Service(Channels);

#[tonic::async_trait]
impl ProgramStreams for Service {
    type SubscribeManyStream = futures_util::stream::SelectAll<ReceiverStream>;
    type SubscribeStream = futures_util::stream::SelectAll<ReceiverStream>;

    async fn subscribe(
        &self,
        request: Request<SubscribeRequest>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        let pubkey: Pubkey = request.into_inner().program.parse().map_err(
            |e: shipstern_core::KeyFromStrError| {
                Status::new(tonic::Code::InvalidArgument, e.to_string())
            },
        )?;

        static NO_TX: [WeakSender; 0] = [];
        let txs = self.0.get(&pubkey).map_or(NO_TX.as_slice(), AsRef::as_ref);

        let stream = futures_util::stream::select_all(txs.iter().filter_map(new_receiver_stream));

        Ok(Response::new(stream))
    }

    async fn subscribe_many(
        &self,
        request: Request<SubscribeManyRequest>,
    ) -> Result<Response<Self::SubscribeManyStream>, Status> {
        let pubkeys: Vec<Pubkey> = request
            .into_inner()
            .programs
            .iter()
            .map(|p| {
                p.parse().map_err(|e: shipstern_core::KeyFromStrError| {
                    Status::new(tonic::Code::InvalidArgument, e.to_string())
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        let stream = futures_util::stream::select_all(
            pubkeys
                .iter()
                .filter_map(|key| self.0.get(key))
                .flatten()
                .filter_map(new_receiver_stream),
        );

        Ok(Response::new(stream))
    }
}

pub type ReceiverStream =
    futures_util::stream::Map<BroadcastStream<Any>, fn(RecvItem) -> UpdateItem>;

type RecvItem = Result<Any, BroadcastStreamRecvError>;
type UpdateItem = Result<SubscribeUpdate, Status>;

/// `None` when the runtime has stopped and dropped the handler's sender.
fn new_receiver_stream(tx: &WeakSender) -> Option<ReceiverStream> {
    let rx = tx.upgrade()?.subscribe();

    Some(BroadcastStream::new(rx).map(into_update))
}

// Same status as yellowstone-grpc: https://github.com/rpcpool/yellowstone-grpc/blob/4c95bb8e1863667670162ec6eb59435e95a0e663/yellowstone-grpc-geyser/src/grpc.rs#L2098
// tonic ends the response after the first `Err`, so the client sees it once and must resubscribe.
fn into_update(item: RecvItem) -> UpdateItem {
    match item {
        Ok(parsed) => Ok(SubscribeUpdate {
            parsed: Some(parsed),
        }),
        Err(BroadcastStreamRecvError::Lagged(_)) => {
            Err(Status::internal("lagged to receive geyser messages"))
        },
    }
}

#[derive(Debug)]
pub struct Server(stop::StopTx, JoinHandle<Result<(), transport::Error>>);

#[inline]
fn flatten_error<T>(res: Result<Result<T, transport::Error>, JoinError>) -> Result<T, Error> {
    Ok(res??)
}

impl Future for Server {
    type Output = Result<(), Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.1).poll(cx).map(flatten_error)
    }
}

impl Server {
    pub fn run(config: GrpcConfig, desc_sets: &[&[u8]], channels: Channels) -> Result<Self, Error> {
        let GrpcConfig { address } = config;

        let mut reflection = tonic_reflection::server::Builder::configure()
            .register_encoded_file_descriptor_set(stream::DESCRIPTOR_SET);

        for desc in desc_sets {
            reflection = reflection.register_encoded_file_descriptor_set(desc);
        }

        let reflection = reflection.build_v1alpha()?;

        let (stop, rx) = stop::channel();
        Ok(Self(
            stop,
            tokio::task::spawn(async move {
                transport::Server::builder()
                    .add_service(reflection)
                    .add_service(ProgramStreamsServer::new(Service(channels)))
                    .serve_with_shutdown(address, rx.as_unit())
                    .await
            }),
        ))
    }

    pub async fn stop(self) -> Result<(), Error> {
        self.0.maybe_send();
        flatten_error(self.1.await)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use shipstern_proto::stream::program_streams_client::ProgramStreamsClient;

    use super::*;

    const PROGRAM: &str = "11111111111111111111111111111111";

    fn msg(n: u8) -> Any {
        Any {
            type_url: "test".into(),
            value: vec![n],
        }
    }

    /// A tonic client yields `None` after the server's error status, so the lag tests check the
    /// server side: wait up to 2 s for it to drop every receiver of these channels.
    async fn receivers_dropped(txs: &[&broadcast::Sender<Any>]) -> bool {
        let wait = async {
            while txs.iter().any(|tx| tx.receiver_count() > 0) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };

        tokio::time::timeout(Duration::from_secs(2), wait)
            .await
            .is_ok()
    }

    /// Over a real socket a lag reaches the client as one `INTERNAL` status, and
    /// then tonic ends the response, so the server drops its receiver.
    #[tokio::test]
    async fn a_lagged_client_gets_one_status_and_then_the_stream_ends() {
        let tx = broadcast::channel(2).0;
        let channels = Channels::from([(PROGRAM.parse().unwrap(), Box::from([tx.downgrade()]))]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let incoming = futures_util::stream::unfold(listener, |listener| async {
            Some((listener.accept().await.map(|(socket, _)| socket), listener))
        });
        let server = tokio::spawn(
            transport::Server::builder()
                .add_service(ProgramStreamsServer::new(Service(channels)))
                .serve_with_incoming(incoming),
        );

        let mut client = ProgramStreamsClient::connect(format!("http://{address}"))
            .await
            .unwrap();
        let mut stream = client
            .subscribe(Request::new(SubscribeRequest {
                program: PROGRAM.into(),
            }))
            .await
            .unwrap()
            .into_inner();

        // The current-thread runtime runs the server only at the next await, so
        // all five land before the server reads one.
        for n in 0..5 {
            tx.send(msg(n)).unwrap();
        }

        let first = stream.message().await.unwrap_err();
        assert_eq!(first.code(), tonic::Code::Internal);
        assert_eq!(first.message(), "lagged to receive geyser messages");

        assert!(receivers_dropped(&[&tx]).await);

        server.abort();
    }

    /// A lag on one program ends the whole `subscribe_many` response, so the server drops the
    /// other program's receiver too.
    #[tokio::test]
    async fn a_lag_on_one_program_ends_subscribe_many_for_every_program() {
        const OTHER: &str = "SysvarC1ock11111111111111111111111111111111";

        let lagged = broadcast::channel(2).0;
        let other = broadcast::channel(2).0;
        let channels = Channels::from([
            (PROGRAM.parse().unwrap(), Box::from([lagged.downgrade()])),
            (OTHER.parse().unwrap(), Box::from([other.downgrade()])),
        ]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let incoming = futures_util::stream::unfold(listener, |listener| async {
            Some((listener.accept().await.map(|(socket, _)| socket), listener))
        });
        let server = tokio::spawn(
            transport::Server::builder()
                .add_service(ProgramStreamsServer::new(Service(channels)))
                .serve_with_incoming(incoming),
        );

        let mut client = ProgramStreamsClient::connect(format!("http://{address}"))
            .await
            .unwrap();
        let mut stream = client
            .subscribe_many(Request::new(SubscribeManyRequest {
                programs: vec![PROGRAM.into(), OTHER.into()],
            }))
            .await
            .unwrap()
            .into_inner();

        // The server subscribes every program before it answers, so `other` has a receiver now.
        assert_eq!(other.receiver_count(), 1);

        // The current-thread runtime runs the server only at the next await, so
        // all five land before the server reads one.
        for n in 0..5 {
            lagged.send(msg(n)).unwrap();
        }

        let first = tokio::time::timeout(Duration::from_secs(2), stream.message()).await;
        assert_eq!(first.unwrap().unwrap_err().code(), tonic::Code::Internal);

        assert!(receivers_dropped(&[&lagged, &other]).await);

        server.abort();
    }

    #[tokio::test]
    async fn a_client_stream_ends_when_the_runtime_stops() {
        let tx = broadcast::channel(2).0;
        let channels = Channels::from([(PROGRAM.parse().unwrap(), Box::from([tx.downgrade()]))]);

        let mut stream = Service(channels)
            .subscribe(Request::new(SubscribeRequest {
                program: PROGRAM.into(),
            }))
            .await
            .unwrap()
            .into_inner();

        // The runtime drops the handlers, which hold the only strong senders.
        drop(tx);

        let next = tokio::time::timeout(Duration::from_secs(2), stream.next()).await;
        assert!(matches!(next, Ok(None)), "{next:?}");
    }

    #[test]
    fn a_bad_descriptor_set_is_an_error() {
        let address = "127.0.0.1:0".parse().unwrap();
        let res = Server::run(
            GrpcConfig { address },
            &[b"\xff".as_slice()],
            Channels::new(),
        );

        assert!(matches!(res, Err(Error::Reflection(_))));
    }
}

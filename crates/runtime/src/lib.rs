#![deny(
    clippy::disallowed_methods,
    clippy::suspicious,
    clippy::style,
    clippy::clone_on_ref_ptr,
    missing_debug_implementations,
    missing_copy_implementations
)]
#![warn(clippy::pedantic, missing_docs)]
#![allow(clippy::module_name_repetitions)]

//! Shipstern provides a simple API for requesting, parsing, and consuming data
//! from Yellowstone.

use std::sync::Arc;

use config::BufferConfig;
use tokio::sync::{mpsc, oneshot};
use yellowstone_grpc_proto::tonic::Status;

use crate::sources::{FilterUpdates, SourceContext, SourceExitStatus};

#[cfg(feature = "prometheus")]
pub extern crate prometheus;
#[cfg(feature = "prometheus")]
pub mod metrics;
pub extern crate shipstern_core;
pub extern crate thiserror;
pub use shipstern_core::bs58;

mod buffer;
pub mod builder;
pub mod config;
mod handle;
pub mod handler;
pub mod instruction;

pub mod sources;

/// Utility functions for the Shipstern runtime.
pub mod util;

pub mod filter_pipeline;

pub use handle::{FilterUpdateError, RuntimeHandle};
pub use handler::{Handler, HandlerResult, Pipeline};
pub use shipstern_core::CommitmentLevel;
pub use util::*;
use yellowstone_grpc_proto::geyser::SubscribeUpdate;

use crate::{
    builder::RuntimeBuilder,
    sources::{FilterUpdateSource, SourceTrait},
};

/// An error thrown by the Shipstern runtime.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A system I/O error.
    #[error("I/O error")]
    Io(#[from] std::io::Error),
    /// An error returned by a Yellowstone server.
    #[error("Yellowstone client builder error")]
    YellowstoneBuilder(#[from] yellowstone_grpc_client::GeyserGrpcBuilderError),
    /// An error returned by a Yellowstone client.
    #[error("Yellowstone client error")]
    YellowstoneClient(#[from] yellowstone_grpc_client::GeyserGrpcClientError),
    /// An error occurring when the Yellowstone client stops early.
    #[error("Yellowstone client crashed")]
    ClientHangup,
    /// An error occurring when the Yellowstone server closes the connection.
    #[error("Yellowstone stream hung up unexpectedly")]
    ServerHangup,
    /// A gRPC error returned by the Yellowstone server.
    #[error("Yellowstone stream returned an error")]
    YellowstoneStatus(#[from] yellowstone_grpc_proto::tonic::Status),
    /// An error occurring when a datasource is not configured correctly.
    #[error("Yellowstone stream config error")]
    ConfigError,
    /// An error occurring when a runtime error occurs.
    #[error("Other error")]
    Other(#[from] Box<dyn std::error::Error + Send + Sync>),
}

/// The main runtime for Shipstern.
///
/// `S` defaults to a boxed source, so a bare `Runtime` is one whose source was
/// picked at startup.
#[derive(Debug)]
pub struct Runtime<S: SourceTrait = Box<dyn SourceTrait>> {
    buffer: BufferConfig,
    source: S,
    pipelines: handler::PipelineSets,
    filter_updates: FilterUpdates,
    filter_state: Arc<handle::FilterState>,
    #[cfg(feature = "prometheus")]
    metrics_registry: prometheus::Registry,
}

impl Runtime {
    /// Create a new runtime builder. The source is chosen when it is built,
    /// either as a value with
    /// [`try_build_with`](RuntimeBuilder::try_build_with) or from a config
    /// document with [`try_build`](RuntimeBuilder::try_build).
    ///
    /// ```rust, ignore
    /// // A source value, whose type is inferred.
    /// Runtime::builder()
    ///     .account(Pipeline::new(AccountParser, [Handler]))
    ///     .build_with(YellowstoneGrpcSource::from_config(grpc), buffer);
    ///
    /// // A config document, naming the source it configures.
    /// Runtime::builder()
    ///     .account(Pipeline::new(AccountParser, [Handler]))
    ///     .build::<YellowstoneGrpcSource>(config);
    ///
    /// // A source picked at startup.
    /// let source: Box<dyn SourceTrait> = match kind {
    ///     Kind::Grpc => Box::new(YellowstoneGrpcSource::from_config(grpc)),
    ///     Kind::Jetstream => Box::new(JetstreamSource::from_config(jetstream)),
    /// };
    ///
    /// Runtime::builder()
    ///     .account(Pipeline::new(AccountParser, [Handler]))
    ///     .build_with(source, buffer);
    /// ```
    ///
    pub fn builder() -> RuntimeBuilder { RuntimeBuilder::default() }
}

impl<S: FilterUpdateSource> Runtime<S> {
    /// Create a handle for changing this runtime's subscription once it runs.
    /// Only sources implementing [`FilterUpdateSource`] have one. Take it before
    /// running, since the run methods consume the runtime.
    ///
    /// ```rust, ignore
    /// let runtime = Runtime::builder()
    ///     .account(Pipeline::new(TokenProgramAccParser, [Handler]))
    ///     .try_build::<YellowstoneGrpcSource>(config)?;
    ///
    /// let handle = runtime.handle();
    /// tokio::spawn(runtime.run_async());
    ///
    /// handle.update_filters(|filters| filters.merge(TokenProgramAccParser.id(), extra_owner))?;
    /// ```
    ///
    #[must_use]
    pub fn handle(&self) -> RuntimeHandle { RuntimeHandle::new(Arc::clone(&self.filter_state)) }
}

impl<S: SourceTrait> Runtime<S> {
    /// Create a Tokio runtime and run the Shipstern runtime in it, exiting the
    /// process on error. See [`Self::try_run`] to handle errors and
    /// [`Self::run_async`] to bring your own Tokio runtime.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use shipstern::Pipeline;
    /// use shipstern_spl_token_parser::{AccountParser, InstructionParser};
    ///
    /// // MyHandler is a handler that implements the Handler trait
    /// // NOTE: The main function is not async
    /// fn main() {
    ///     Runtime::builder()
    ///         .account(Pipeline::new(AccountParser, [MyHandler]))
    ///         .instruction(Pipeline::new(InstructionParser, [MyHandler]))
    ///         .build::<YellowstoneGrpcSource>(config)
    ///         .run(); // Process will exit if an error occurs
    /// }
    /// ```
    #[inline]
    pub fn run(self) { util::handle_fatal(self.try_run()); }

    /// Error returning variant of [`Self::run`].
    ///
    /// # Errors
    /// This function returns an error if the runtime crashes.
    #[inline]
    pub fn try_run(self) -> Result<(), Box<Error>> {
        tokio::runtime::Runtime::new()
            .map_err(|e| Box::new(e.into()))?
            .block_on(self.try_run_async())
    }

    /// Run the Shipstern runtime on the current Tokio runtime, exiting the process
    /// on error. See [`Self::try_run_async`] to handle errors and [`Self::run`] to
    /// have a Tokio runtime created for you.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use shipstern_parser::{
    ///     token_extension_program::{
    ///         AccountParser as TokenExtensionProgramAccParser,
    ///         InstructionParser as TokenExtensionProgramIxParser,
    ///     },
    ///     token_program::{
    ///         AccountParser as TokenProgramAccParser, InstructionParser as TokenProgramIxParser,
    ///     },
    /// };
    ///
    /// // MyHandler is a handler that implements the Handler trait
    ///
    /// #[tokio::main]
    /// async fn main() {
    ///     Runtime::builder()
    ///         .account(Pipeline::new(TokenProgramAccParser, [MyHandler]))
    ///         .account(Pipeline::new(TokenExtensionProgramAccParser, [MyHandler]))
    ///         .instruction(Pipeline::new(TokenExtensionProgramIxParser, [MyHandler]))
    ///         .instruction(Pipeline::new(TokenProgramIxParser, [MyHandler]))
    ///         .build::<YellowstoneGrpcSource>(config)
    ///         .run_async()
    ///         .await;
    /// }
    /// ```
    #[inline]
    pub async fn run_async(self) { util::handle_fatal(self.try_run_async().await); }

    /// Error returning variant of [`Self::run_async`].
    ///
    /// # Errors
    /// This function returns an error if the runtime crashes.
    ///
    /// # Panics
    /// Only panics if the rustls crypto provider fails to install.
    ///
    /// # Shutdown Flows
    ///
    /// ```text
    /// ┌─────────────────────────────────────────────────────────────────────┐
    /// │                         RUNTIME SELECT!                             │
    /// │                                                                     │
    /// │   Signal ─────────────────┐                                         │
    /// │   (Ctrl+C, SIGTERM)       │                                         │
    /// │                           ▼                                         │
    /// │                    ┌─────────────┐     ┌─────────────┐              │
    /// │                    │Signal wins  │────▶│stop_buffer()│              │
    /// │                    │select!      │     │drops rx     │              │
    /// │                    └─────────────┘     └──────┬──────┘              │
    /// │                           │                   │                     │
    /// │                           ▼                   ▼                     │
    /// │                      Ok(()) exit      Source task                   │
    /// │                                       aborted on return             │
    /// │                                                                     │
    /// ├─────────────────────────────────────────────────────────────────────┤
    /// │                                                                     │
    /// │   Buffer ─────────────────┐                                         │
    /// │   (rx recv error/close)   │                                         │
    /// │                           ▼                                         │
    /// │                    ┌─────────────┐                                  │
    /// │                    │Buffer wins  │────▶ Err(YellowstoneStatus)      │
    /// │                    │select!      │      or Ok(StopCode)             │
    /// │                    └─────────────┘                                  │
    /// │                                                                     │
    /// ├─────────────────────────────────────────────────────────────────────┤
    /// │                                                                     │
    /// │   SourceExit ─────────────┐                                         │
    /// │   (source task ended)     │                                         │
    /// │                           ▼                                         │
    /// │                    ┌─────────────┐                                  │
    /// │                    │SourceExit   │                                  │
    /// │                    │wins select! │                                  │
    /// │                    └──────┬──────┘                                  │
    /// │                           │                                         │
    /// │        ┌──────────────┬───┴──------───┬──────────────┐              │
    /// │        ▼              ▼               ▼              ▼              │
    /// │   Completed      StreamEnded      StreamError     Error             │
    /// │   (finite src)  (unexpected)        (gRPC)        (other)           │
    /// │        │              │               │              │              │
    /// │        ▼              ▼               ▼              ▼              │
    /// │   drain -> Ok    ServerHangup     ServerHangup     Other            │
    /// │                                                                     │
    /// │    ┌──────────────────────────────────────────────────────────┐     │
    /// │    │ ReceiverDropped: join the buffer and return its result,  │     │
    /// │    │ so a buffer error that closed rx is still the error      │     │
    /// │    └──────────────────────────────────────────────────────────┘     │
    /// └─────────────────────────────────────────────────────────────────────┘
    /// ```
    #[tracing::instrument("Runtime::run", skip(self))]
    #[allow(clippy::too_many_lines)]
    pub async fn try_run_async(self) -> Result<(), Box<Error>> {
        enum StopType<S> {
            Signal(S),
            Buffer(Result<(), Error>),
            SourceExit(Result<Result<SourceExitStatus, Error>, oneshot::error::RecvError>),
        }

        let (tx, updates_rx) =
            mpsc::channel::<Result<SubscribeUpdate, Status>>(self.buffer.sources_channel_size);

        let (status_tx, status_rx) = oneshot::channel::<Result<SourceExitStatus, Error>>();

        #[cfg(feature = "prometheus")]
        metrics::register_metrics(&self.metrics_registry);

        let mut filter_updates = self.filter_updates;

        // Subscribe with the latest set, so an update sent before running is in the
        // first request. Marking it seen stops the source resending it.
        let filters = filter_updates.borrow_and_update().clone();

        let source = self.source;

        // Ends with the run, so a handle kept past it cannot trigger a warning about a
        // source that is gone.
        let mut watchers = tokio::task::JoinSet::new();
        let reads = filter_updates.reads();

        watchers.spawn(async move {
            loop {
                reads.stalled().await;

                tracing::warn!(
                    grace_secs = handle::UNREAD_UPDATE_GRACE.as_secs(),
                    "A filter update has gone unread by the source. A source can be slow while it \
                     reconnects, but if this repeats, check that the `FilterUpdateSource` reads \
                     `ctx.filter_updates` in `connect`: one that ignores the slot drops every \
                     update"
                );
            }
        });

        // Release the runtime's own reference so the slot closes once every
        // handle is gone, and a source that waits on updates is not left
        // waiting on a sender that can never produce one.
        drop(self.filter_state);

        // Hold a sender until the exit status is reported. The source drops its
        // own when it returns, and without this the buffer could see the
        // channel close before the runtime learns how the source ended.
        let status_guard = tx.clone();

        // Abort the source when this function returns or is dropped. Otherwise it
        // keeps its subscription open. The buffer stops itself on drop.
        let _source_guard = util::AbortOnDrop(
            tokio::spawn(async move {
                let ctx = SourceContext {
                    filters,
                    tx,
                    filter_updates,
                };

                let _ = status_tx.send(source.connect(ctx).await);

                drop(status_guard);
            })
            .abort_handle(),
        );

        let signal;

        #[cfg(unix)]
        {
            use futures_util::stream::{FuturesUnordered, StreamExt};
            use tokio::signal::unix::SignalKind;

            let mut stream = [
                SignalKind::hangup(),
                SignalKind::interrupt(),
                SignalKind::quit(),
                SignalKind::terminate(),
            ]
            .into_iter()
            .map(|k| {
                tokio::signal::unix::signal(k).map(|mut s| async move {
                    s.recv().await;
                    Ok(k)
                })
            })
            .collect::<Result<FuturesUnordered<_>, _>>()
            .map_err(|e| Box::new(e.into()))?;

            signal = async move { stream.next().await.transpose() }
        }

        #[cfg(not(unix))]
        {
            use std::fmt;

            use futures_util::TryFutureExt;

            struct CtrlC;

            impl fmt::Debug for CtrlC {
                fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result { f.write_str("^C") }
            }

            signal = tokio::signal::ctrl_c()
                .map_ok(|()| Some(CtrlC))
                .map_err(Into::into);
        }

        let mut buffer = buffer::Buffer::run_yellowstone(self.buffer, updates_rx, self.pipelines);

        // Biased so the source's status beats the buffer's close: the status
        // is sent before the last sender drops, and a source `Err` must not be
        // read as the buffer's clean `Ok(())`.
        let stop_ty = tokio::select! {
            biased;

            s = signal => StopType::Signal(s),
            status = status_rx => StopType::SourceExit(status),
            b = buffer.wait_for_stop() => StopType::Buffer(b),
        };

        match stop_ty {
            StopType::Signal(Ok(Some(s))) => {
                tracing::warn!("{s:?} received, shutting down...");
                Self::force_stop_buffer(buffer).await;
                Ok(())
            },
            StopType::Signal(Ok(None)) => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "Signal handler returned None",
            )
            .into()),
            StopType::Buffer(result) => result,
            StopType::Signal(Err(e)) => Err(e),
            StopType::SourceExit(Ok(Err(err))) => {
                tracing::error!(err = %Chain(&err), "Source stopped: error");
                Err(err)
            },
            StopType::SourceExit(Ok(Ok(status))) => match status {
                SourceExitStatus::ReceiverDropped => {
                    tracing::info!("Source stopped: receiver dropped");
                    buffer.join().await.map(stop::StopCode::as_unit)
                },
                SourceExitStatus::Completed => {
                    tracing::info!("Source completed successfully; draining runtime buffer");
                    buffer.wait_for_stop().await
                },
                SourceExitStatus::StreamEnded => {
                    tracing::warn!("Source stopped: stream ended unexpectedly");
                    Err(Error::ServerHangup)
                },
                SourceExitStatus::StreamError { code, message } => {
                    tracing::error!(?code, %message, "Source stopped: stream error");
                    Err(Error::YellowstoneStatus(Status::new(code, message)))
                },
                SourceExitStatus::Error(msg) => {
                    tracing::error!(%msg, "Source stopped: error");
                    Err(Error::Other(msg.into()))
                },
            },
            StopType::SourceExit(Err(_)) => {
                tracing::warn!("Source task ended without reporting, most likely a panic");
                Err(Error::ClientHangup)
            },
        }?;

        Ok(())
    }

    async fn force_stop_buffer(buffer: buffer::Buffer) {
        match buffer.join().await {
            Err(e) => tracing::warn!(err = %Chain(&e), "Error stopping runtime buffer"),
            Ok(c) => c.as_unit(),
        }
    }
}

#[cfg(test)]
mod load_tests;
#[cfg(test)]
mod runtime_tests;

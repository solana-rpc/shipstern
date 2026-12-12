use std::{collections::BTreeMap, num::NonZero};

use async_trait::async_trait;
use bytesize::ByteSize;
use clap::ValueEnum;
use futures_util::StreamExt;
use shipstern::{
    sources::{FromConfig, SourceContext, SourceExitStatus, SourceTrait},
    CommitmentLevel, Error as ShipsternError,
};
use yellowstone_fumarole_client::{
    stream::FumaroleEvent, FumaroleClient, FumaroleSubscribeConfig, DEFAULT_PARA_DATA_STREAMS,
};
pub use yellowstone_grpc_proto::tonic::codec::CompressionEncoding;
use yellowstone_grpc_proto::{geyser::SubscribeRequest, tonic::Status};

///
/// A `Source` implementation for Yellowstone Fumarole.
///
/// Fumarole differs from a gRPC server:
/// - When any footer filter sets `include_certificates`, every footer filter gets the
///   certificates. A handler can see `Some` certificates that it did not ask for.
/// - Slot statuses carry no `bank_id`, so a slot status does not identify one bank. The gRPC
///   source advice to keep the bank that reaches confirmed does not work here.
/// - Fumarole ignores `interslot_updates`, but it applies `filter_by_commitment`. So
///   `slot_interslot_updates(true)` adds the processed, confirmed and finalized statuses,
///   but no `CreatedBank` or `Dead`. A dead slot comes as one of these statuses, with
///   `dead_error` set.
///
#[derive(Debug)]
pub struct YellowstoneFumaroleSource {
    config: FumaroleConfig,
}

#[derive(Default, Copy, Debug, serde::Deserialize, Clone, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum ShipsternCompressionEncoding {
    Gzip,
    #[default]
    Zstd,
}

impl From<ShipsternCompressionEncoding> for CompressionEncoding {
    fn from(val: ShipsternCompressionEncoding) -> Self {
        match val {
            ShipsternCompressionEncoding::Gzip => CompressionEncoding::Gzip,
            ShipsternCompressionEncoding::Zstd => CompressionEncoding::Zstd,
        }
    }
}

#[derive(Clone, Default, serde::Deserialize, clap::Args)]
#[serde(rename_all = "kebab-case")]
pub struct FumaroleConfig {
    /// The endpoint of the Yellowstone Fumarole server.
    #[arg(long, env)]
    pub endpoint: String,
    /// The token to use for authentication.
    #[arg(long, env, hide_env_values = true)]
    pub x_token: Option<String>,
    /// Name of the persistent subscriber to use
    #[arg(long, env)]
    pub subscriber_name: String,
    /// Slot commitment level. Unset gives processed.
    #[arg(long, env)]
    pub commitment_level: Option<CommitmentLevel>,
    /// max incoming decoded message size in bytes
    #[arg(long, env)]
    pub max_decoding_message_size: Option<usize>,
    /// accepted compression encoding
    #[arg(long, env)]
    pub accept_compression: Option<ShipsternCompressionEncoding>,
}

// Written by hand so a `{config:?}` never prints the token.
impl std::fmt::Debug for FumaroleConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // No `..`, so a new field does not compile until it is listed here.
        let Self {
            endpoint,
            x_token,
            subscriber_name,
            commitment_level,
            max_decoding_message_size,
            accept_compression,
        } = self;

        f.debug_struct("FumaroleConfig")
            .field("endpoint", endpoint)
            .field("x_token", &x_token.as_ref().map(|_| "<redacted>"))
            .field("subscriber_name", subscriber_name)
            .field("commitment_level", commitment_level)
            .field("max_decoding_message_size", max_decoding_message_size)
            .field("accept_compression", accept_compression)
            .finish()
    }
}

// fumarole-client 0.9 has no Default, so the struct literal must set the window fields it ignores.
#[expect(deprecated)]
impl From<FumaroleConfig> for yellowstone_fumarole_client::config::FumaroleConfig {
    fn from(config: FumaroleConfig) -> Self {
        yellowstone_fumarole_client::config::FumaroleConfig {
            endpoint: config.endpoint,
            x_token: config.x_token,
            max_decoding_message_size_bytes: config.max_decoding_message_size.unwrap_or(usize::MAX),
            x_metadata: BTreeMap::new(),
            response_compression: config.accept_compression.map(Into::into),
            request_compression: config.accept_compression.map(Into::into),
            initial_connection_window_size: ByteSize::mb(100),
            initial_stream_window_size: ByteSize::mib(9),
        }
    }
}

/// Keep the gRPC code of a stream error, so an auth failure does not read as an internal one.
fn status_of(error: &(dyn std::error::Error + 'static)) -> Status {
    let mut source = Some(error);
    while let Some(err) = source {
        if let Some(status) = err.downcast_ref::<Status>() {
            return status.clone();
        }
        source = err.source();
    }
    Status::internal(error.to_string())
}

impl FromConfig for YellowstoneFumaroleSource {
    type Config = FumaroleConfig;

    fn from_config(config: Self::Config) -> Self { Self { config } }
}

#[async_trait]
impl SourceTrait for YellowstoneFumaroleSource {
    async fn connect(&self, ctx: SourceContext) -> Result<SourceExitStatus, ShipsternError> {
        let SourceContext { filters, tx, .. } = ctx;

        let subscriber_name = self.config.subscriber_name.clone();

        let fumarole_subscribe_config = FumaroleSubscribeConfig {
            num_data_plane_tcp_connections: NonZero::new(DEFAULT_PARA_DATA_STREAMS).unwrap(),
            ..Default::default()
        };

        let mut fumarole_client = match FumaroleClient::connect(self.config.clone().into()).await {
            Ok(client) => client,
            Err(e) => {
                tracing::error!(err = %e, "Fumarole source connection failed");
                return Err(ShipsternError::Other(Box::new(e)));
            },
        };

        // fumarole-client 0.9 panics below its SHARDED_DOWNLOAD_MINIMUM_MINOR_VERSION.
        const MIN_SERVICE_MINOR_VERSION: u64 = 39;
        let version = fumarole_client
            .version()
            .await
            .map_err(ShipsternError::YellowstoneStatus)?
            .version;
        if !semver::Version::parse(&version).is_ok_and(|v| v.minor >= MIN_SERVICE_MINOR_VERSION) {
            return Err(ShipsternError::Other(
                format!("Fumarole service version {version} is not supported").into(),
            ));
        }

        let mut subscribe_request = SubscribeRequest::from(filters);

        if let Some(commitment_level) = self.config.commitment_level {
            subscribe_request.commitment = Some(commitment_level as i32);
        }

        let mut subscription = match fumarole_client
            .subscribe_with_config(
                subscriber_name,
                subscribe_request,
                fumarole_subscribe_config,
            )
            .await
        {
            Ok(session) => session,
            Err(status) => {
                tracing::error!(
                    code = ?status.code(),
                    message = status.message(),
                    "Fumarole source subscription failed"
                );
                return Err(ShipsternError::YellowstoneStatus(status));
            },
        };

        let exit_status = loop {
            match subscription.next().await {
                Some(Ok(FumaroleEvent::Data { update, .. })) => {
                    if tx.send(Ok(update)).await.is_err() {
                        tracing::info!("Receiver dropped, stopping source");
                        break SourceExitStatus::ReceiverDropped;
                    }
                },
                Some(Ok(FumaroleEvent::SlotEnded { .. })) => {},
                Some(Err(error)) => {
                    let status = status_of(&error);
                    let _ = tx.send(Err(status.clone())).await;
                    break SourceExitStatus::StreamError {
                        code: status.code(),
                        message: status.message().to_string(),
                    };
                },
                None => {
                    tracing::info!("Source returned None, exiting");
                    break SourceExitStatus::StreamEnded;
                },
            }
        };

        Ok(exit_status)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use shipstern::sources::{FromConfig, SourceContext, SourceTrait};
    use shipstern_core::Filters;
    use tokio::sync::mpsc;

    use super::{FumaroleConfig, YellowstoneFumaroleSource};

    #[test]
    fn connect_reports_connection_errors_instead_of_panicking() {
        let runtime = tokio::runtime::Runtime::new().expect("runtime should build");

        runtime.block_on(async {
            let source = YellowstoneFumaroleSource::from_config(FumaroleConfig {
                endpoint: "http://127.0.0.1:9".to_string(),
                subscriber_name: "test-subscriber".to_string(),
                ..FumaroleConfig::default()
            });
            let (tx, mut rx) = mpsc::channel(1);

            let result = source
                .connect(SourceContext::new(Filters::new(HashMap::new()), tx))
                .await;

            let Err(shipstern::Error::Other(err)) = result else {
                panic!("expected a connect error, got {result:?}");
            };
            assert!(err.is::<yellowstone_fumarole_client::ConnectError>());
            assert!(rx.try_recv().is_err());
        });
    }

    /// `{config:?}` shows that a token is set, never its value.
    #[test]
    fn debug_hides_the_token() {
        let config = FumaroleConfig {
            x_token: Some("secret-token".to_string()),
            ..FumaroleConfig::default()
        };

        let printed = format!("{config:?}");

        assert!(!printed.contains("secret-token"), "{printed}");
        assert!(printed.contains("<redacted>"), "{printed}");
    }

    /// Each field must be a flag. clap rejects a required positional after an optional one.
    #[test]
    fn a_cli_can_flatten_the_config() {
        use clap::CommandFactory;

        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            config: FumaroleConfig,
        }

        Cli::command().debug_assert();
    }

    /// The help text shows the env var name for the token, never its value.
    #[test]
    fn help_hides_the_token_value() {
        use clap::Args;

        let command = FumaroleConfig::augment_args(clap::Command::new("test"));
        let token = command
            .get_arguments()
            .find(|arg| arg.get_id() == "x_token")
            .expect("the config has an x_token argument");

        assert!(token.is_hide_env_values_set());
    }
}

# Shipstern

Shipstern is a comprehensive framework for building program-aware, real-time Solana data pipelines. It provides the core components—runtime, parser definitions, and handler interfaces—needed to transform raw on-chain events into structured, actionable data. Shipstern supports the registration of custom data sources, allowing developers to integrate various data streams seamlessly.

Solana change events, following the Yellowstone gRPC specification, are received from the source and routed through pluggable parsers. This enables developers to log, store, or stream enriched data for indexing, analytics, and downstream consumption.

## Table of Contents

- [Shipstern](#shipstern)
  - [Table of Contents](#table-of-contents)
  - [Problem Solving](#problem-solving)
  - [Features](#features)
  - [Quick Start](#quick-start)
  - [Parsers](#parsers)
    - [Built-in](#built-in)
    - [Codegen Macro](#codegen-macro)
  - [Official Sources](#official-sources)
  - [Running Tests](#running-tests)
  - [Developer Resources](#developer-resources)
  - [Maintainers](#maintainers)

## Problem Solving

Shipstern solves core challenges for Solana dApp developers:

- **Cost Efficiency**: Share Dragon's Mouth subscriptions and filter only the data you care about.
- **Operational Simplicity**: Lightweight setup, minimal external dependencies.
- **Observability**: Built-in Prometheus metrics for lag, throughput, and error tracking.
- **Composability**: Independent, reusable parser crates that can deserialize complex cross-program interactions (CPI).

## Features

- **🛠 Parser + Handler Architecture**: Build pipelines that transform raw Solana events into structured models and trigger custom logic.
- **🔥 Flexible Source Integration**: Register custom data sources or use existing ones like Dragon's Mouth for Solana Geyser streams.
- **✨ IDL-Based Code Generation**: Generate type-safe parsers directly from your Solana program's IDL using a procedural macro, eliminating manual deserialization and improving maintainability.
- **📈 Metrics Support**: Register your own Prometheus registry for unified metrics reporting.
- **🧪 Offline Testing with Fixtures**: Test parsers without connecting to live Solana nodes using devnet fixtures.
- **🔄 gRPC Streaming API**: Serve parsed program events directly to external systems or clients.

## Quick Start

The repo builds with Rust 1.97.1 (`rust-toolchain.toml`). `shipstern-mock`,
`shipstern-solana-rpc-source`, `shipstern-solana-snapshot-source` and `shipstern-jetstream-source`
use Agave `~4.3.2`, whose crates need Rust 1.97.1 or newer.

A minimal example using Token Program parsers and a Logger handler:

```rust
use std::path::PathBuf;

use clap::Parser;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
use shipstern::Pipeline;
use shipstern_spl_token_parser::{AccountParser, InstructionParser};
use shipstern_yellowstone_grpc_source::YellowstoneGrpcSource;

#[derive(clap::Parser)]
#[command(version, author, about)]
pub struct Opts {
    #[arg(long, short)]
    config: PathBuf,
}

#[derive(Debug)]
pub struct Logger;

impl<V: std::fmt::Debug + Sync, R: Sync> shipstern::Handler<V, R> for Logger {
    async fn handle(&self, value: &V, _raw: &R) -> shipstern::HandlerResult<()> {
        tracing::info!(?value);
        Ok(())
    }
}

fn main() {
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("Failed to install rustls crypto provider");

    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::from_default_env())
        .with(tracing_subscriber::fmt::layer())
        .init();

    let Opts { config } = Opts::parse();
    let config = std::fs::read_to_string(config).expect("Error reading config file");
    let config = toml::from_str(&config).expect("Error parsing config");

    shipstern::Runtime::builder()
        .account(Pipeline::new(AccountParser, [Logger]))
        .instruction(Pipeline::new(InstructionParser, [Logger]))
        .build::<YellowstoneGrpcSource>(config)
        .run();
}
```

```shell
RUST_LOG=info cargo run -- --config "./Shipstern.toml"
```

Metrics are collected into a `prometheus::Registry` you hand to the runtime with `.metrics(registry)`. The runtime serves no HTTP endpoint of its own; push the gathered metrics to a Pushgateway, as [`examples/prometheus`](./examples/prometheus) does on a 30-second interval. `docker-compose.yaml` starts a Pushgateway on `:9091` and a Prometheus that scrapes it, so the metrics show up at `http://localhost:9090`.

To run prometheus, you need to have docker and docker-compose installed on your machine. To start the services, run the following command:

```bash
sudo docker-compose up
```

## Parsers

### Built-in

| Address                                       | Public Name              | Parser                                                                                |
| --------------------------------------------- | ------------------------ | ------------------------------------------------------------------------------------- |
| `TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA` | **Token Program**        | [shipstern-spl-token-parser](./crates/spl-token-parser)                               |
| `TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb` | **Token Extensions**     | [shipstern-spl-token-extensions-parser](./crates/spl-token-extensions-parser)         |
| `SPoo1Ku8WFXoNDMHPsrGSTSG1Y47rzgn41SLUNakuHy` | **SPL Stake Pool**       | [shipstern-stake-pool-parser](./crates/stake-pool-parser)                             |
| `BPFLoaderUpgradeab1e11111111111111111111111` | **BPF Loader Upgradeable** | [shipstern-bpf-loader-parser](./crates/bpf-loader-parser)                           |

Two more parsers carry no program address, because they read block-level updates
rather than a program's accounts and instructions:
[shipstern-block-meta-parser](./crates/block-meta-parser) for `BlockMeta` and
[shipstern-slot-parser](./crates/slot-parser) for `Slot`.

No crate parses block footers. Write a `Parser` for `BlockFooterUpdate`, set
`PrefilterBuilder::block_footers` in its prefilter, and register it with
`RuntimeBuilder::block_footer`. The gRPC source sends footers on an Alpenglow cluster,
and the Fumarole source forwards the footer filter. A server on yellowstone-grpc proto
12.7 or older ignores the footer filter. The jetstreamer source sends none.

### Codegen Macro

The `shipstern-proc-macro` crate provides the `include_shipstern_parser!` procedural macro, which generates a Shipstern parser from an Anchor IDL or a Codama JSON IDL.

To use it, add the following dependencies to your `Cargo.toml`:

```toml
[dependencies]
borsh = { version = "^1.0.0", features = ["derive"] }
shipstern-core = { version = "0.14.0" }
shipstern-parser = { version = "0.14.0" }
shipstern-proc-macro = { version = "0.14.0" }
prost = "0.14.4"
```

The generated code imports `shipstern_core` and derives `BorshDeserialize` / `BorshSerialize`, so both `shipstern-core` and the Borsh `derive` feature are required.

`prost` is required when any crate in the build turns on the `proto` feature, because the macro then emits prost code.

To parse events, including self-CPI events, enable the `program-events` feature. Note that it also changes `InstructionParser::Output` from `Instructions` to `ProgramEventOutput`:

```toml
shipstern-proc-macro = { version = "0.14.0", features = ["program-events"] }
```

The macro converts an Anchor IDL at compile time. A legacy Anchor IDL needs the program id in `metadata.address`. Codama JSON also works. See [Parse an Anchor Program Without the Codama CLI](./docs/anchor-idl-parser.md) and [Generate a Shipstern Parser from an Anchor or Codama IDL](./docs/codama-parser-generation.md).

Then, import and invoke the macro in your code. Specify the path to your IDL file relative to your crate root:

```rust
use shipstern_proc_macro::include_shipstern_parser;

include_shipstern_parser!("path/to/idl.json");
```

The generated account and instruction parsers will be available under a module named after the program.

### Handling Discriminator Collisions

Some programs define multiple instruction variants that share the same discriminator. When the variants have **different account counts**, the generated `InstructionParser` disambiguates automatically — it tries the variant with the most accounts first and falls back to smaller ones:

```rust
// Just works — no custom resolver needed.
let parser = my_program::InstructionParser;
```

When two or more variants share both the same discriminator **and** the same account count, the default parser cannot disambiguate and returns an error at runtime. In that case, implement `InstructionResolver` and use `CustomInstructionParser`:

```rust
use shipstern_core::ParseError;

#[derive(Debug, Copy, Clone)]
struct MyResolver;

impl my_program::InstructionResolver for MyResolver {
    fn resolve(
        &self,
        accounts: &[shipstern_core::KeyBytes<32>],
        data: &[u8],
    ) -> Result<my_program::Instructions, ParseError> {
        // Custom disambiguation logic for the ambiguous discriminator.
        if data.first() == Some(&0x09) {
            // ... inspect data or accounts to decide which variant ...
        }

        // Delegate everything else to the default resolver.
        my_program::resolve_instruction_default(accounts, data)
    }
}

let parser = my_program::CustomInstructionParser(MyResolver);
```

## Official Sources

Shipstern supports several official data sources for ingesting Solana account and transaction data. Each source is provided as a Rust crate and can be configured in your Shipstern pipeline. Below is a summary of the available sources:

| Source Crate                                                          | Description                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| --------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [`yellowstone-grpc-source`](./crates/yellowstone-grpc-source)         | **Dragon's Mouth (gRPC Source)**: Scalable and reliable streaming of account and transaction data from Solana nodes via the Dragon's Mouth Geyser plugin. Can be self-hosted or accessed via commercial vendors. See the [Dragon's Mouth documentation](https://docs.triton.one/project-yellowstone/dragons-mouth-grpc-subscriptions) and [Yellowstone repository](https://github.com/rpcpool/yellowstone-grpc) for more details.                                                                              |
| [`yellowstone-fumarole-source`](./crates/yellowstone-fumarole-source) | **Fumarole Reliable Streams**: Scalable, reliable, and persistent streaming of Solana accounts and transactions. Fumarole merges data from multiple nodes for high availability, supports consumer groups for horizontal scalability, and allows clients to resume streams after interruptions. Currently in limited beta—contact Triton support for access. [Learn more](https://blog.triton.one/introducing-yellowstone-fumarole) or see the [GitHub repo](https://github.com/rpcpool/yellowstone-fumarole). |
| [`solana-rpc-source`](./crates/solana-rpc-source)                     | **Solana RPC Source**: Pulls account data directly from a Solana node's JSON-RPC API. It fetches the accounts of a prefilter's **owners** with `getProgramAccounts` and the accounts named by key with `getMultipleAccounts`; with keys set, the owners only narrow them. It fetches the keys, cuckoo keys too, 100 per call and one call at a time, and each call has its own context slot. The `filters` comparisons apply, and `Lamports` is checked in the client. For the SPL Token and Token-2022 programs, an Agave node rejects a `Memcmp` at offset 0 or 32 that is not 32 bytes, so the run fails. The RPC API cannot scan every account, so a prefilter with neither keys nor owners, such as `accounts_include_all` or one with only `filters`, receives nothing and the source logs a warning. A prefilter that requires a transaction signature receives no accounts, since RPC accounts have no signature. |
| [`solana-snapshot-source`](./crates/solana-snapshot-source)           | **Solana Snapshot Source**: Loads and processes Solana ledger snapshots for offline or historical analysis. It selects accounts on a prefilter's account keys (including cuckoo keys) and owners, then applies its data filters (`Memcmp`, `DataSize`, and the rest). When a prefilter sets both keys and owners, an account must match both. A prefilter that sets neither, such as `accounts_include_all`, receives every account that passes its data filters. A prefilter that requires a transaction signature receives no accounts, since snapshot accounts have no signature.                                                                                                                                                                                                                                                                                                                                                                                                    |
| [`jetstreamer-source`](./crates/jetstreamer-source)                   | **Jetstreamer Source**: Replays historical blocks from [Old Faithful](https://github.com/rpcpool/yellowstone-faithful) archives over a slot or epoch range, emitting the same `SubscribeUpdate` messages as a live stream. Archives hold only finalized history, so replayed slots report `SLOT_FINALIZED`. The package is `shipstern-jetstream-source`. It takes `jetstreamer-firehose` from git (`vaultic-win/jetstreamer` rev `e522a67e`), so cargo cannot publish this version of the package to crates.io. That rev reads the `VATDebit` rewards that the first block of each epoch holds from epoch 1064 on. The first jetstreamer release with this fix, v0.10.0, is only on GitHub and needs Agave 4.4. The source sends no block footers, and its `bank_id` is the slot. See [`examples/jetstreamer`](./examples/jetstreamer).                                                                |
| [`preconf-source`](./crates/preconf-source)                           | **Triton Preconfirmations Source**: Streams the transactions that the Harmonic block builder and Jito BAM nodes report during the slot, as `SubscribeUpdateTransaction` with a minimal meta. Harmonic reports a transaction before the leader executes it, and BAM after the leader commits it. A preconf is an early signal, not settlement. It usually arrives ahead of Geyser when the client runs near the feed region. A slot can be skipped or forked out, and a leader can restart a slot. Triton must enable each feed on the token. See the [crate README](./crates/preconf-source/README.md), [`examples/preconf`](./examples/preconf) and the [Triton docs](https://docs.triton.one/chains/solana/preconfirmations-grpc). |

The `bank_id` of an update depends on the source. The gRPC source passes the validator's
value, which is local to one server. Fumarole slot statuses have no `bank_id`. The
jetstreamer source sets the slot, and the preconf source sets 0. The snapshot source sets
the slot on its one slot status. The RPC and snapshot sources send account updates with
no `bank_id`.

Refer to the crate documentation for setup instructions and configuration options.

## Running Tests

Parser tests use the `RPC_ENDPOINT` environment variable to fetch fixture data from a Solana RPC node. If not set, it defaults to `https://api.devnet.solana.com`.

**Inline (one-off):**

```bash
RPC_ENDPOINT=https://my-rpc.example.com cargo test
```

**Persistent per-project via `.cargo/config.toml`:**

Create `.cargo/config.toml` in the repo root:

```toml
[env]
RPC_ENDPOINT = "https://my-rpc.example.com"
```

This applies to every `cargo` invocation inside this workspace. The file is gitignored so each developer can use their own RPC provider.

A bare `cargo test` does not cover everything CI runs. See [Running Tests](./CONTRIBUTING.md#running-tests) in the contributing guide for the full set.

## Developer Resources

- [**Mock Testing for Parsers**](./crates/mock/README.md): Load and replay devnet accounts or transactions offline.
- [**Usage Examples**](./examples/): A variety of example projects that demonstrate how to use the features.
- [**Example Shipstern Configuration**](./Shipstern.example.toml): Starter TOML file for pipeline configuration.
- [**Generate Parsers from IDL**](./docs/codama-parser-generation.md): Generate a Shipstern parser from an Anchor or Codama IDL with the `include_shipstern_parser!` macro, including how to declare self-CPI event envelopes in Codama.
- [**Parse an Anchor Program**](./docs/anchor-idl-parser.md): Point the macro at an Anchor IDL, and fix the compile errors a bad one produces.

## Maintainers

This project is developed by [Jupiter](https://jup.ag/), [ABK Labs](https://abklabs.com/), and [Triton One](https://triton.one/).

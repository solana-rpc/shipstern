# Changelog

All notable changes to this project will be documented in this file.

This project follows [Keep a Changelog](https://keepachangelog.com/en/1.0.0/)
and adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- `shipstern-yellowstone-grpc-source`: HTTP/2 keepalive in every mode, and a 30 s idle timeout in the slot checkpoint mode. A stream with nothing but pings for 30 s counts as lost, and the source subscribes again from the checkpoint ([#483](https://github.com/solana-rpc/shipstern/pull/483) by @senzenn).

### Changed

- **Breaking** `shipstern-proc-macro` and the instruction parser crates: instruction parsers select their program with `transaction_accounts_include`, not `transaction_accounts`. The runtime merges all instruction parsers into one filter, so it received only transactions that touched every program. Include keys merged into `InstructionPipeline::ID` now widen it ([#395](https://github.com/solana-rpc/shipstern/pull/395), from #340 by @hack-wrench and @senzenn).
- `shipstern`: a bundled `FilterPipeline` also checks its transaction filter in the client and skips a transaction that the filter rejects, on every source. The check drops a false cuckoo match, and a filter update through `RuntimeHandle` does not change it. `DynPipeline::client_filter` is new and returns `None` by default ([#395](https://github.com/solana-rpc/shipstern/pull/395) by @senzenn).

### Fixed

- `shipstern`: a `FilterPipeline` transaction include replaces the parser's program key, and the user's exclude, vote and signature values now apply; `Prefilter::merge` dropped them. A broad include key such as wSOL makes the server send more transactions ([#395](https://github.com/solana-rpc/shipstern/pull/395) by @senzenn).
- `shipstern-solana-rpc-source`: each account carries the slot the RPC server read it at (the response's context slot). It used to carry the slot from a `getSlot` call made before the request. The source no longer makes that call. A reply without a context slot fails the run ([#492](https://github.com/solana-rpc/shipstern/pull/492) by @senzenn, from [#435](https://github.com/solana-rpc/shipstern/pull/435) by @Estereg).
- `shipstern-solana-rpc-source`: the first failing owner aborts the other owners' requests, and a stopped runtime returns `ReceiverDropped` instead of an error ([#492](https://github.com/solana-rpc/shipstern/pull/492) by @senzenn, from [#436](https://github.com/solana-rpc/shipstern/pull/436) by @Estereg).
- `shipstern-solana-snapshot-source`: the bank load no longer holds a runtime worker for its minutes of blocking work ([#492](https://github.com/solana-rpc/shipstern/pull/492) by @senzenn, from [#432](https://github.com/solana-rpc/shipstern/pull/432) by @Estereg).
- `shipstern-solana-snapshot-source`: a stopped runtime stops the account sends and the source returns `ReceiverDropped`. It used to log one error per account and report `Completed`. The scan still walks the rest of the ledger ([#492](https://github.com/solana-rpc/shipstern/pull/492) by @senzenn, from [#403](https://github.com/solana-rpc/shipstern/pull/403) by @Estereg).
- `shipstern-mock`: fixture fetching no longer panics when parallel tests create the `fixtures` directory at once. Each fixture file is written through a temp file and a rename, so a concurrent reader never sees a half-written fixture ([#492](https://github.com/solana-rpc/shipstern/pull/492) by @senzenn, from [#421](https://github.com/solana-rpc/shipstern/pull/421) by @Estereg).

## [0.13.0] - 2026-11-12

### Added

- `shipstern-preconf-source`: a source for Triton Harmonic and BAM preconfirmations. Each preconfirmed transaction arrives as a `SubscribeUpdateTransaction` with a per-slot `index` and a meta that carries only the outcome. A prefilter matches only static account keys, not keys from a lookup table, and the source sends no slot updates. When a stream drops, the source subscribes again with backoff (`auto-reconnect`, `reconnect-max-retries`) ([#359](https://github.com/solana-rpc/shipstern/pull/359), [#360](https://github.com/solana-rpc/shipstern/pull/360) and [#361](https://github.com/solana-rpc/shipstern/pull/361) for [#328](https://github.com/solana-rpc/shipstern/issues/328) by @senzenn).
- `shipstern-core`, `shipstern`: `PrefilterBuilder::block_footers` and `RuntimeBuilder::block_footer` subscribe to Alpenglow block footers, with `shipstern_block_footers_*` metrics. `CoordinatorSource` and the jetstreamer source deliver no footers ([#358](https://github.com/solana-rpc/shipstern/pull/358), from #354 by @senzenn).

### Changed

- **Breaking** `shipstern-mock`, `shipstern-solana-rpc-source`, `shipstern-solana-snapshot-source` and `shipstern-jetstream-source`: moved to Agave 4.3.2, which needs Rust 1.97.1. The Agave crates use `~4.3.2`, so a fresh build does not resolve Agave 4.4, which needs Rust 1.98.1 ([#388](https://github.com/solana-rpc/shipstern/pull/388) closing [#367](https://github.com/solana-rpc/shipstern/issues/367) by @senzenn).
- `shipstern-solana-snapshot-source`: loads the snapshot archives with `solana-runtime` and no longer depends on `solana-ledger`, so its build no longer compiles RocksDB ([#388](https://github.com/solana-rpc/shipstern/pull/388) closing [#367](https://github.com/solana-rpc/shipstern/issues/367) by @senzenn).
- `shipstern-jetstream-source`: no longer depends on `jetstreamer-utils`, which it did not use ([#386](https://github.com/solana-rpc/shipstern/pull/386) by @grooviegermanikus).
- **Breaking** for struct literals: `shipstern-block-meta-parser`'s `BlockMetaUpdate` gains `bank_id`, so on the gRPC source a parsed block meta can join the slot and footer updates of its bank on (`slot`, `bank_id`) ([#389](https://github.com/solana-rpc/shipstern/pull/389) by @senzenn).
- **Breaking** `shipstern-block-coordinator`: `InstructionSlot` gains `bank_id`, and `AccountSlot` gains `bank_id`, `parent_slot` and `blockhash`, so a consumer can check that consecutive slots chain. `CoordinatorError` gains `ConflictingBlockIdentity`, for a stream that contradicts itself about which block a slot holds (from [#363](https://github.com/solana-rpc/shipstern/pull/363) by @the-orex and [#366](https://github.com/solana-rpc/shipstern/pull/366) by @kino-andrew).
- **Breaking** for struct literals: `shipstern-core`'s `InstructionShared` now preserves the transaction's `bank_id`, including for nested instructions ([#363](https://github.com/solana-rpc/shipstern/pull/363) by @the-orex).
- **Breaking** `shipstern-core`: `PrefilterBuilder::slot_interslot_updates(true)` also sets `SlotPrefilter::filter_by_commitment` to false, because the server sends interslot statuses such as `CreatedBank` and `Dead` only then. A slot pipeline that sets it now gets every slot status, not only the one at the stream's commitment. Before, the server ignored the setting. Check `status` in the handler. On Fumarole it adds only the processed, confirmed and finalized statuses ([#389](https://github.com/solana-rpc/shipstern/pull/389) by @senzenn).
- **Breaking** `shipstern-core` and `shipstern`, for struct-literal construction and exhaustive matches: `Prefilter` gained `block_footer`, `Builder` gained the public field `block_footer`, and `BuilderError` gained `BlockFooterCollision`. Add `..Default::default()` to a `Prefilter` or `Builder` literal and a wildcard arm to a `BuilderError` match ([#358](https://github.com/solana-rpc/shipstern/pull/358), from #354 by @senzenn).
- **Breaking** all crates: moved to `yellowstone-grpc-proto` ~14.0.1, `yellowstone-grpc-client` 15.0.0, `yellowstone-fumarole-client` 0.9.0 and `yellowstone-block-machine` 0.11.0. Bank-scoped updates carry a `bank_id` ([#358](https://github.com/solana-rpc/shipstern/pull/358), from #353 by @senzenn).
- **Breaking** `shipstern-yellowstone-grpc-source`: a processed stream reconnects through the client's bank replay only with no `from_slot` and no `RuntimeHandle`, and a replay can repeat the cut-off block. A confirmed or finalized stream resumes from a slot checkpoint with the newest filter set. It drops the repeats it has a record of. With no `from_slot`, a loss before the first checkpoint ends the run. `YellowstoneGrpcConfig::reconnect_mode` and `ReconnectMode` say which applies. A processed stream with a `from_slot` or a `RuntimeHandle` ends the run on a stream loss ([#358](https://github.com/solana-rpc/shipstern/pull/358), from #353 by @senzenn, and [#384](https://github.com/solana-rpc/shipstern/pull/384) by @senzenn, with @grooviegermanikus).
- **Breaking** `shipstern-yellowstone-grpc-source`: reconnect needs a server that sends bank IDs (yellowstone-grpc proto 13 or newer) and stores slots. On a yellowstone-grpc proto 12.7 or older server, set `auto-reconnect = false`, or the run ends with `FailedPrecondition` at the first account update or reconnect ([#358](https://github.com/solana-rpc/shipstern/pull/358), from #353 by @senzenn).
- **Breaking** `shipstern-yellowstone-grpc-source`: with `auto-reconnect` on, the client adds its own `blocks_meta` and `slots` filters. A server that allows one filter of a kind refuses a run that also has a block-meta or slot pipeline ([#358](https://github.com/solana-rpc/shipstern/pull/358), from #353 by @senzenn).
- `shipstern-yellowstone-grpc-source`: a confirmed or finalized stream adds its own `slots` filter, so it has a slot to resume from before the first update matches. It caps each reconnect wait at 10s, so the default budget spans about 65s instead of 8.5 minutes. It ends the run at once when the server answers `from_slot` with `from_slot is not supported` ([#358](https://github.com/solana-rpc/shipstern/pull/358) by @Nagaprasadvr).
- **Breaking** `shipstern-yellowstone-grpc-source`: the `reconnect-slot-retention` option, its `reconnect_slot_retention` field and its `RECONNECT_SLOT_RETENTION` env var are removed. A config file that sets it is ignored, and the CLI flag is rejected ([#358](https://github.com/solana-rpc/shipstern/pull/358), from #353 by @senzenn).
- **Breaking** `shipstern-block-coordinator`: the coordinator needs a server that sends bank IDs (yellowstone-grpc proto 13 or newer). `CoordinatorError` gains `MissingBankId`, for a server that sends none, and `BankInTwoSlots`, for one bank ID in two slots. Add a wildcard arm to a `CoordinatorError` match ([#358](https://github.com/solana-rpc/shipstern/pull/358), from #353 by @senzenn).
- **Breaking** `shipstern-block-coordinator`: `BlockMachineCoordinator::run` takes `max_pending_banks`, and the coordinator stops with `CoordinatorError::TooManyPendingBanks` once more banks wait to flush. A slot that never resolves (a lost BlockMeta, a missing commitment, records for a slot the block machine never saw, or a slot that block-machine 0.11 evicts after 300 seconds unfinalized) used to be discarded after 300 slots, or it stalled for good. Now the caller restarts from its checkpoint and replays the slot. Pass `DEFAULT_MAX_PENDING_BANKS` (64), or more if accounts commit at finalized on a slow-finality cluster. `MISSING_PARENT_GRACE_SLOTS` is removed. `CoordinatorError` also gains `ClearedCommittedBank`, and `DiscardReason` gains `Cleared` ([#366](https://github.com/solana-rpc/shipstern/pull/366) by @kino-andrew).
- **Breaking** `shipstern-block-coordinator`: a block whose entry or transaction count does not match its BlockMeta is discarded as incomplete. A block that froze short of entries first waits for them. See Fixed ([#358](https://github.com/solana-rpc/shipstern/pull/358), from #353 by @senzenn, and [#366](https://github.com/solana-rpc/shipstern/pull/366) by @kino-andrew).
- **Breaking** `shipstern-block-coordinator`: `DiscardReason::Untracked` is removed ([#358](https://github.com/solana-rpc/shipstern/pull/358), from #353 by @senzenn).
- **Breaking** `shipstern-block-coordinator`: `CoordinatorSource` does not reconnect, and it ignores `auto-reconnect` and `reconnect-max-retries` ([#358](https://github.com/solana-rpc/shipstern/pull/358), from #353 by @senzenn).
- `shipstern-block-coordinator`: a malformed BlockMeta or Entry is skipped, and a slot reported forked still flushes when it confirms ([#358](https://github.com/solana-rpc/shipstern/pull/358), from #353 by @senzenn).
- **Breaking** `shipstern-yellowstone-fumarole-source`: fumarole-client 0.9 needs a Fumarole service at minor version 39 or newer. An older or unparsable version ends the run with an error at connect ([#358](https://github.com/solana-rpc/shipstern/pull/358), from #353 by @senzenn).
- **Breaking** `shipstern-block-coordinator`: records are kept per bank (`slot`, `bank_id`), and only the bank that reaches confirmed is flushed, because a slot can have more than one bank. `CoordinatorEvent`, `CoordinatorMessage`, `CoordinatorInput` and the `CoordinatorHandle` senders take a `bank_id`, `CoordinatorEvent::SlotDiscarded` carries `bank_ids`, and `CoordinatorEvent::BankDiscarded` is new. `CoordinatorState::pending_slot_count` is now `pending_bank_count`. `CoordinatorSource` stops with an error at the first account update or bank status that has no bank ID. To migrate, pass the update's `bank_id` to the `CoordinatorHandle` senders ([#358](https://github.com/solana-rpc/shipstern/pull/358), from #345 by @senzenn, for [#344](https://github.com/solana-rpc/shipstern/issues/344)).
- `shipstern-block-coordinator`: the repair bank of a dead slot flushes ([#358](https://github.com/solana-rpc/shipstern/pull/358), from #345 by @senzenn), and a confirmed child waits for its fork-reported parent instead of flushing past it ([#358](https://github.com/solana-rpc/shipstern/pull/358) by @Nagaprasadvr).
- `shipstern-block-coordinator`: `CoordinatorSource` requests `EntryUpdateParent` invalidations and releases the payload of a cleared bank at once. Delayed records and lifecycle callbacks cannot restore it, and a replacement bank stays eligible ([#363](https://github.com/solana-rpc/shipstern/pull/363) by @the-orex). The cleared bank is discarded as `DiscardReason::Cleared` and logged at debug, and an `EntryUpdateParent` for a bank that already froze or confirmed stops the coordinator with `ClearedCommittedBank` ([#366](https://github.com/solana-rpc/shipstern/pull/366) by @kino-andrew).
- `shipstern-kafka-sink`: `BufferingHandler` skips an account update with no `bank_id` ([#358](https://github.com/solana-rpc/shipstern/pull/358), from #345 by @senzenn).
- `shipstern-block-coordinator`: `CoordinatorSource` logs one warning that names the block, block meta, block footer and slot pipelines it does not feed, and it no longer asks the server for blocks or block footers ([#389](https://github.com/solana-rpc/shipstern/pull/389) by @senzenn).

### Fixed

- `shipstern-jetstream-source`: a replay of epoch 1064 or later stalled with no error at the first block of an epoch, because the pinned firehose retried unknown `VATDebit` rewards without limit. vaultic-win/jetstreamer e522a67e decodes them, and the source maps them to `RewardType::VatDebit` ([#388](https://github.com/solana-rpc/shipstern/pull/388) closing [#367](https://github.com/solana-rpc/shipstern/issues/367) by @senzenn).
- `shipstern-core`, `shipstern-mock`: a top-level precompile no longer takes the log lines of the next instruction, so `log_messages()` of each later instruction returns its own invoke-to-close range ([#377](https://github.com/solana-rpc/shipstern/pull/377) by @senzenn).
- `shipstern-proc-macro`: generated parsers read and write an enum tag with the width and byte order that Codama `EnumTypeNode.size` gives, so the System nonce account (`u32` tags) decodes ([#378](https://github.com/solana-rpc/shipstern/pull/378) by @senzenn).
- `shipstern-stake-pool-parser`: builds against spl-stake-pool 2.1.1 and later, which no longer re-export `solana_program`. Its parsers derive `Debug` again, so a `Runtime` accepts them ([#382](https://github.com/solana-rpc/shipstern/pull/382) by @senzenn, from [#369](https://github.com/solana-rpc/shipstern/pull/369) by @Abramov12).
- `shipstern-block-meta-parser`, `shipstern-bpf-loader-parser`, `shipstern-spl-token-parser`, `shipstern-spl-token-extensions-parser`, `shipstern-stake-pool-parser`: parser crates build next to `shipstern-bpf-loader-parser`, whose default `proto` feature made the macro emit prost code in them. These five `#[shipstern]` parser crates now depend on `prost` directly, and the `include_shipstern_parser!` docs list `prost` ([#383](https://github.com/solana-rpc/shipstern/pull/383) by @senzenn).
- `shipstern-block-coordinator`: a slot's bank is committed by its own commitment status or by a committed child whose parent blockhash names it. It is never committed by block-machine 0.11's guess of the only bank it has seen. That guess could pick a losing bank whose winner had not arrived yet. The block machine gets a finalize only once the slot's whole ancestry is linked by blockhash, and a cleared bank no longer hides its replacement. Commitments and BlockMetas of banks that never flush count toward `max_pending_banks` (from [#363](https://github.com/solana-rpc/shipstern/pull/363) by @the-orex and [#366](https://github.com/solana-rpc/shipstern/pull/366) by @kino-andrew).
- `shipstern-block-coordinator`: the first flush after start skips only a parent from before the stream. Before, a child that confirmed before a fork-reported parent the stream had seen flushed first and dropped the parent (from [#363](https://github.com/solana-rpc/shipstern/pull/363) by @the-orex and [#366](https://github.com/solana-rpc/shipstern/pull/366) by @kino-andrew).
- `shipstern-block-coordinator`: a child of a dead slot waits for the slot's repair instead of flushing past the slot. A node replays a child only on a frozen parent, so a repair is coming, but its BlockMeta can arrive after the child's, and the repaired slot was lost. A repair that never arrives stops the coordinator with `TooManyPendingBanks` ([#366](https://github.com/solana-rpc/shipstern/pull/366) by @kino-andrew).
- `shipstern-block-coordinator`: a block flushes when its last entry arrives after its BlockMeta, as a server can send it. Block-machine 0.11 freezes on BlockMeta and drops the late entry, so the coordinator discarded the block as incomplete. Its child still flushed, and the confirmed slot was lost for good. The coordinator now counts the late entries itself and holds the block and its commitment until they arrive. A held block counts toward `max_pending_banks`, so an entry that never comes stops the coordinator with `TooManyPendingBanks` instead of leaving a gap. Held entries no longer reach the block machine, so it no longer logs "entry for bank ... that is already frozen" for them ([#366](https://github.com/solana-rpc/shipstern/pull/366) by @kino-andrew).
- `shipstern-block-coordinator`: before anything flushes, the coordinator discards a block whose CreatedBank and first entry the stream never saw, because the stream likely started inside it ([#366](https://github.com/solana-rpc/shipstern/pull/366) by @kino-andrew).
- `shipstern-block-coordinator`: a repair bank that waits for entries puts its dead slot back on the chain, so the slot's child waits for it. Block-machine 0.11 reports a slot's death only once, so when a repair of a dead slot dies too, the coordinator now drops the banks the block machine dropped instead of keeping them pending until `TooManyPendingBanks`. The slot stays open for a later repair ([#366](https://github.com/solana-rpc/shipstern/pull/366) by @kino-andrew).
- `shipstern-block-coordinator`: accounts flush in chain order, like instructions. A child confirmed before its fork-reported parent no longer flushes its accounts first, which let cleanup drop the parent's account records without a count ([#366](https://github.com/solana-rpc/shipstern/pull/366) by @kino-andrew).
- `shipstern-block-coordinator`: discarded markers and confirms are pruned only behind both flush frontiers. At startup, with one frontier still unset, pruning by the other dropped a confirm the account drain still needed and stopped it for good ([#366](https://github.com/solana-rpc/shipstern/pull/366) by @kino-andrew).
- `shipstern-block-coordinator`: `CoordinatorSource` skips a slot status that this proto version does not define and logs a warning. Before, such a status without a bank ID stopped the source with "Slot status has no bank ID", and one with a bank ID reached the block machine, which read it as processed ([#366](https://github.com/solana-rpc/shipstern/pull/366) by @kino-andrew).
- `shipstern`: a run whose buffer stops on a stream error returns that error, also when the source then reports `ReceiverDropped`. Before, the runtime logged the error and returned `Ok(())` ([#384](https://github.com/solana-rpc/shipstern/pull/384) by @senzenn).
- `shipstern-yellowstone-grpc-source`: with `ReconnectMode::SlotResume`, a slot status other than confirmed or finalized, for example processed, is kept for each bank of a slot. Before, the same status of a second bank in that slot was dropped as a repeat. After a resume to another server process, bank IDs are numbered again, so such a status can come again, or an ID can match another bank's and drop a status ([#387](https://github.com/solana-rpc/shipstern/pull/387) by @grooviegermanikus). A `Completed` or `Dead` is never dropped as a repeat, because a slot can die or complete again ([#389](https://github.com/solana-rpc/shipstern/pull/389) by @senzenn).

## [0.12.0] - 2026-10-11

### Added

- `shipstern-core`: `PrefilterBuilder::account_cuckoo`, `transaction_cuckoo_accounts_include` and `block_cuckoo_accounts_include` send account sets as Yellowstone cuckoo filters; merging unions the sets. richat 13.0.2 accepts only the account variant and rejects the transaction and block fields with `InvalidArgument`, which stops the source ([#334](https://github.com/solana-rpc/shipstern/pull/334) closing [#330](https://github.com/solana-rpc/shipstern/issues/330) by @senzenn).
- `SourceTrait` is object safe, and `Box<dyn SourceTrait>` and `Box<dyn FilterUpdateSource>` are sources, so a binary can pick a source from its config at startup and build once. `Runtime` and `stream::Server` default their source parameter to `Box<dyn SourceTrait>` ([#308](https://github.com/solana-rpc/shipstern/pull/308) by @kespinola).
- `shipstern-core`: `TransactionPrefilter::token_accounts` and `PrefilterBuilder::transaction_token_accounts` pass Yellowstone's `token_accounts` ([rpcpool/yellowstone-grpc#762](https://github.com/rpcpool/yellowstone-grpc/pull/762)) through; merging disagreeing modes takes the wider one and drops `accounts_exclude` ([#339](https://github.com/solana-rpc/shipstern/pull/339) by @L0STE).
- `shipstern-proc-macro`: accept Anchor 0.1.0 and legacy IDLs with `shipstern-codama-from-anchor` ([#337](https://github.com/solana-rpc/shipstern/pull/337), [#329](https://github.com/solana-rpc/shipstern/issues/329) by @senzenn).

### Changed

- **Breaking** for struct-literal construction: `AccountPrefilter` gained `cuckoo_accounts`, and `TransactionPrefilter` and `BlockPrefilter` gained `cuckoo_accounts_include` ([#334](https://github.com/solana-rpc/shipstern/pull/334) by @senzenn).
- **Breaking** for custom sources: `SourceTrait` is down to one method, `connect(&self, ctx: SourceContext) -> Result<SourceExitStatus, Error>`. The `Config` associated type, the `new` constructor, `connect_with_filter_updates` and the `oneshot` exit-status sender are gone. `SourceContext` is a `#[non_exhaustive]` struct carrying the filter set derived from the registered pipelines, the update sender, and the filter update slot, so adding to it later does not break sources again. A source returns its exit status instead of sending it, and an `Err` from `connect` now ends the run with that error instead of a generic `ClientHangup`. `FilterUpdateSource` stays a marker; implementing it means `connect` reads `ctx.filter_updates`. Nothing checks that promise: a source that implements the marker and destructures the context with `..` keeps the slot open without reading it, so `RuntimeHandle::update_filters` returns `Ok` and the update is never applied, with no error or log. To migrate: delete `type Config` and `new`, merge any `connect_with_filter_updates` body into `connect`, destructure the context with `let SourceContext { filters, tx, .. } = ctx;`, and return the status you used to send. Add a one-line `FromConfig` impl if the source should still be built from a config document. `SourceContext::new(filters, tx)` builds a context for driving a source directly in tests ([#308](https://github.com/solana-rpc/shipstern/pull/308) by @kespinola).
- **Breaking** for callers: `RuntimeBuilder` and `StreamBuilder` no longer take a source type parameter, so one pipeline set can be built against any source. The source is chosen at build time. `try_build_with` infers it from the source value. `try_build(config)` and `build(config)` require `S: FromConfig` and name the source with a turbofish, so `Runtime::<YellowstoneGrpcSource>::builder()...build(config)` becomes `Runtime::builder()...build::<YellowstoneGrpcSource>(config)`, and likewise for `stream::Server`. Generic code bounded on `S: SourceTrait` that named `S::Config` must bound on `S: FromConfig` instead ([#308](https://github.com/solana-rpc/shipstern/pull/308) by @kespinola).
- `shipstern-solana-rpc-source`: `SolanaAccountsRpcSource::new` is removed; use `FromConfig::from_config`. `shipstern-jetstream-source` streams inside `connect` instead of spawning a detached task. `shipstern-yellowstone-fumarole-source`, `shipstern-solana-rpc-source` and `shipstern-jetstream-source` return `Err` from `connect` when they fail, where they used to send `SourceExitStatus::Error(..)` or `SourceExitStatus::StreamError { .. }`. The fumarole and jetstream run errors keep the original error's type. `shipstern-solana-rpc-source` still reports the error as a string. `shipstern-solana-snapshot-source` ends the run with the scan error itself rather than its debug string ([#308](https://github.com/solana-rpc/shipstern/pull/308) by @kespinola).
- `shipstern-core`: merging two prefilters that name the same comparison, one of them written with a repeat, now keeps the comparison instead of dropping it and widening ([#333](https://github.com/solana-rpc/shipstern/pull/333) by @senzenn).
- `shipstern-proc-macro`: map fields are generated as `Vec<{Base}Entry>` with `key` and `value` instead of `Vec<u8>`, and set fields as a `Vec` of their item, which proto schemas emit as `repeated` ([#342](https://github.com/solana-rpc/shipstern/pull/342) by @senzenn).

### Fixed

- `shipstern-spl-token-extensions-parser`: the instruction parser no longer decodes instructions of other programs, such as SPL Token, as Token-2022 output ([#351](https://github.com/solana-rpc/shipstern/pull/351) for [#281](https://github.com/solana-rpc/shipstern/issues/281) by @senzenn).
- `shipstern-proc-macro`: with `program-events`, an event that a program emits both as a self-CPI and as a `Program data:` log line is returned once, not twice ([#350](https://github.com/solana-rpc/shipstern/pull/350) by @senzenn).
- `shipstern-proc-macro`: a type that links to an event's payload now compiles and decodes, and an event that holds another event's payload is no longer skipped. The payload is emitted as a defined type. With `program-events`, only fields inside event wrappers take `Evt` names, and a linked event's own message is now named `Evt{Name}` ([#343](https://github.com/solana-rpc/shipstern/pull/343) closing [#335](https://github.com/solana-rpc/shipstern/issues/335) and [#336](https://github.com/solana-rpc/shipstern/issues/336) by @senzenn).
- `shipstern-core`: `Prefilter::builder().account_filters(..)` drops repeated comparisons before checking the limit of four, so a config that repeats one is no longer refused ([#333](https://github.com/solana-rpc/shipstern/pull/333) closing [#331](https://github.com/solana-rpc/shipstern/issues/331) by @senzenn).
- `shipstern-proc-macro`: generated parsers read number discriminators at their declared width, skip the bytes after a fixed option's `None` tag, return the ambiguity error for an account count that two same-discriminator instructions share, keep instruction proto messages named like a type (renamed `Ix{Name}`), and derive serde on the account wrapper ([#342](https://github.com/solana-rpc/shipstern/pull/342) by @senzenn).
- `shipstern-proc-macro`: an instruction that leaves off a trailing account with a fixed address now parses with that address instead of failing, unless the list looks shifted ([#347](https://github.com/solana-rpc/shipstern/pull/347) by @senzenn).

## [0.11.0] - 2026-09-18

### Changed

- `shipstern-proc-macro`: the deprecation note on `cpi_event_discriminator` and `cpi_event_payload_offset` no longer names a removal version. The 0.9.0 entry below promised their removal for the 0.10 release, which did not happen; they are still parsed and honoured as the fallback for IDLs that declare no CPI event envelope, and no removal version is established. That entry is corrected in place, since it promised a removal consumers may have planned around.
- `shipstern-proc-macro`: bumped the `codama-nodes` pin from `=0.9.1` to `=0.13.2`. codama rewrote its node shapes in 0.9.3, a patch release on the `0.9.1` this repo was pinned to, and 0.10 through 0.13 carry that forward: child nodes are boxed, counts, sizes and offsets moved from `usize` to `u64`, `fixed` and `isOptional` moved from `bool` to `Option<bool>`, and `programNode.origin` became a closed `anchor | shank` enum. An absent `fixed` or `isOptional` still reads as `false`, the value codama 0.9 deserialized it to, so no account or instruction layout changes. The pin stays exact rather than a caret because the macro reads these node types directly, so their Rust shapes are part of its API surface and codama is pre-1.0 ([#322](https://github.com/solana-rpc/shipstern/pull/322) by @senzenn).
- **Breaking** for IDLs that declare a non-standard `programNode.origin`: any value other than `"anchor"` or `"shank"` no longer loads. It previously deserialized into a free-form `Option<String>` and was silently dropped; codama 0.13 models the field as a closed enum, so it is rejected when the IDL loads, with a message naming the offending value and the accepted set. Omitting the field is still fine ([#322](https://github.com/solana-rpc/shipstern/pull/322) by @senzenn).

### Fixed

- `shipstern-proc-macro`: byte and string fields now honour the Codama length prefix declared in the IDL. Every `sizePrefixTypeNode` was decoded with borsh's native `u32` little-endian prefix, so any other width or endianness (`u8`, `u16`, `u64`, `u128`, big-endian, `shortU16`) read the wrong length and misaligned every field after it. A `u64` LE prefix, for instance, took the low four bytes as the length and the high four as payload, shifting the field and dropping four bytes off its tail. **Decoded output changes for affected IDLs**, and the loss is not recoverable after the fact: replaying an already-truncated payload cannot bring back bytes that were never emitted, so consumers who need the full value must reparse from the original transaction data. No IDL bundled in this repo is affected; all of their prefixes are `u32`/`le` ([#325](https://github.com/solana-rpc/shipstern/pull/325) by @Aursen).
- `shipstern-proc-macro`: counts, sizes and offsets now render as unsuffixed integer literals in generated parsers. Bare `quote!` interpolation of a Rust integer emits a suffixed literal, so a codama field typed `usize` produced `558usize` and pinned the generated code to that width; the emitted parsers compare against `data.len()` and declare `usize` consts, so those literals stop compiling the moment codama widens a count, size or offset, even though the IDL never changed. Generated output changes textually; parsing behaviour does not ([#321](https://github.com/solana-rpc/shipstern/pull/321) by @senzenn).

## [0.10.0] - 2026-09-10

### Changed

- `shipstern.parse` and `shipstern.handle` are now `debug` spans instead of `info`, so they no longer spam `info`-level trace output ([#313](https://github.com/solana-rpc/shipstern/pull/313) by @ultrasilicon).
- Bumped the Solana/Agave dependency stack from `3.x` to `4.2.2`. This is the half of Transaction V1 (SIMD-0385) support that lives in the dependency graph: `VersionedMessage::V1` first appears in `solana-message` 4.0.0, so a 3.x build cannot represent a v1 message at all. [#304](https://github.com/solana-rpc/shipstern/pull/304) already surfaced the inline budget as `InstructionShared::transaction_config`. Raises MSRV from 1.90 to 1.93, which Agave 4.2.2 requires (`iter::chain` in const contexts at 1.91, `MaybeUninit::write_copy_of_slice` at 1.93); see [#209](https://github.com/solana-rpc/shipstern/issues/209). `enable_tx_v1` is activated on devnet and testnet. On mainnet-beta the feature account is funded but still owned by the System program with no data, so it is staged rather than queued. Devnet is already carrying v1 traffic.
- Bumped `spl-token-2022` from 10 to 11, forced by Agave 4.2.2's `spl-token-group-interface ^0.7.2`. Brings the `PermissionedBurn` extension and its authority type, added to the proto `AuthorityType` enum as value 17, and replaces `OptionalNonZeroPubkey` with `MaybeNull<Address>`. `NativeExtensionData` still rejects `PermissionedBurn`, because there is no proto message for `PermissionedBurnConfig` yet.
- **Wire-visible behaviour change**: `UpdateGroupAuthority.new_authority` now reports `None` where it previously emitted the all-zero sentinel pubkey as a real key. It was built as an unconditional `Some(..)`; `MaybeNull::get()` maps the sentinel to `None` (`Address::NONE` is `[0u8; 32]`, so null and the zero key are the same value, exactly as in the deleted `opt_nonzero_pubkey_to_bytes` helper). `InitializeGroup.update_authority` is unchanged, because it already went through that helper. This is a fix, but consumers reading `new_authority` will see a changed value.
- `shipstern-solana-snapshot-source`: `bank_forks_utils::load_bank_forks` was replaced upstream by `try_load_bank_forks_from_snapshot`, which takes no blockstore and returns `Option`. Two consequences beyond the signature. The source no longer opens the blockstore at `AccessType::PrimaryForMaintenance`, so it no longer takes an exclusive RocksDB lock on the ledger directory, and it now fails with a clear error when the snapshot archives directory holds nothing loadable. Account scanning moved from the now-private `AccountsDb::scan_accounts` to `Bank::scan_all_accounts`; accounts-db 4.x deleted `ScanOrder` entirely (`ScanConfig` is `pub(crate)` and carries only an abort flag), so startup account updates are no longer emitted in pubkey-sorted order. Nothing in shipstern relied on that order.
- `shipstern-solana-rpc-source`: `solana-client` 4.x replaced `get_program_accounts_with_config` with `get_program_ui_accounts_with_config`, which returns RPC-encoded `UiAccount`s. The owner is now parsed from a base58 string and the data decoded, so a malformed owner or an undecodable payload fails the source where previously neither could happen.
- `shipstern-bpf-loader-parser`: `solana-loader-v3-interface` 7 dropped the `Migrate` and `ExtendProgramChecked` variants, so the instruction match is exhaustive and an unknown discriminant now fails earlier, in `UpgradeableLoaderInstruction::try_from_slice`.
- `shipstern-jetstream-source`: `TransactionStatusMeta.err` is serialized with `wincode` instead of `bincode`. Agave's own `solana-storage-proto` moved that same proto field to wincode in 4.2, and the field carries opaque bytes, so nothing but convention keeps the two ends agreeing. The encoders still produce identical bytes for `TransactionError`, so no consumer sees a change today. `bincode` moves to a dev-dependency there, where a test asserts it does not produce v1 transaction wire bytes.

### Fixed

- `shipstern-jetstream-source`: convert `VersionedMessage::V1` instead of failing to build, and carry its inline budget through to the proto. The message conversion matched only Legacy and V0 and hardcoded `config: None`. Adding the match arm alone would have compiled and then silently dropped every V1 inline budget, and since `versioned` is `true` for both V0 and V1, erased the distinction between them on the wire. `config` presence is what marks a message as V1, so it is now wrapped unconditionally: a V1 message that sets no budget fields still serializes as `Some(TransactionConfig::default())`. V1 carries no address lookup tables, and its lifetime specifier maps onto the existing `recent_blockhash` field ([#310](https://github.com/solana-rpc/shipstern/issues/310)).
- `shipstern-jetstream-source`: map `RewardType::DeactivatedStake`, added in Agave 4.2 with a matching proto `DeactivatedStake = 5`. The `transaction_status_meta` reward mapping had a catch-all arm that turned it into `Unspecified`, losing the reward type for anyone reading it ([#310](https://github.com/solana-rpc/shipstern/issues/310)).
- `shipstern-jetstream-source`: Agave 4.2 removed `RewardInfo::commission`, so `keyed_rewards` forwards the exact `commission_bps` instead of deriving it from a percentage. The percent field is still filled in where the basis points divide evenly, since `shipstern-block-meta-parser` exposes `commission` and has no `commission_bps` to fall back on.

## [0.9.0] - 2026-09-08

### Changed

- **Breaking** for code that matches on `PrefilterError` or builds a prefilter with a struct literal. `PrefilterError` gained variants for the account-filter and data-slice checks, and `AccountPrefilter`, `TransactionPrefilter` and `SlotPrefilter` each gained fields. Neither type is `#[non_exhaustive]`, so an exhaustive `match` on the error and any `AccountPrefilter { accounts, owners }` literal stop compiling; add a wildcard arm and `..Default::default()` respectively. Builder users are unaffected ([#303](https://github.com/solana-rpc/shipstern/issues/303)).
- Bumped `yellowstone-grpc-proto` from `12.4` to `12.6`, picking up the Transaction V1 (SIMD-0385) `Message.config` field and the `cuckoo_account_include` transaction filter. The new filter is not exposed through `TransactionFilter` and is always sent as `None` ([#304](https://github.com/solana-rpc/shipstern/pull/304) by @ultrasilicon).
- `shipstern-jetstream-source`: a parser registered on the `block` pipeline whose prefilter sets `block_meta` or `slot` but none of `include_transactions` / `include_accounts` / `include_entries` no longer receives a `Block` update. Previously any `block_meta`/`slot` prefilter forced its filter ID into the block match list, so such a parser received a header-only `Block`: `transactions` and `accounts` were always empty. Use a `block_meta` pipeline instead.

### Deprecated

- `shipstern-proc-macro`: the `cpi_event_discriminator` and `cpi_event_payload_offset` macro arguments are ignored, with a deprecation warning at the call site, when the IDL declares a CPI event envelope. They still apply to IDLs that declare none. No removal version is currently established ([#299](https://github.com/solana-rpc/shipstern/pull/299) by @senzenn).

### Added

- The Yellowstone gRPC source replaces the live subscription mid-stream, so a changing filter set no longer costs a reconnect. `Runtime::handle` hands out a cheap `Clone` `RuntimeHandle` before `run` consumes the runtime; `filters` reports the last set handed to the source, `update_filters` patches it under a lock, `send_filter_update` replaces it wholesale, and `reset_filters` restores the registered set. The handle exists only for sources implementing `FilterUpdateSource`, which today is gRPC alone, so taking one from any other source is a compile error rather than a runtime one. Keys are parser IDs, except for instruction parsers, which the runtime bundles behind a single `InstructionPipeline::ID` entry. A set naming a parser with no registered pipeline is refused with `FilterUpdateError::UnknownParser` before anything is sent, and `Ok(())` means the set reached the source rather than that the server applied it ([#302](https://github.com/solana-rpc/shipstern/pull/302) by @senzenn, [#305](https://github.com/solana-rpc/shipstern/pull/305) and [#307](https://github.com/solana-rpc/shipstern/pull/307) by @kespinola).
- `Filters` gained `get`, `parser_ids`, `insert`, `merge`, and `remove`, keyed by parser ID, so the next subscription can be built without reaching into the map by hand ([#305](https://github.com/solana-rpc/shipstern/pull/305) by @kespinola).
- `Prefilter` can express the rest of Yellowstone's subscription surface, which `impl From<Filters> for SubscribeRequest` previously hardcoded to empty. `AccountPrefilter` gained `filters` (memcmp, data size, token-account state, and lamport comparisons, via the new `AccountFilter`, `MemcmpData` and `LamportsCmp` types) and `nonempty_txn_signature`; `TransactionPrefilter` gained `accounts_exclude`, `vote` and `signature`; `SlotPrefilter` gained `interslot_updates`; and the Yellowstone gRPC source config gained `accounts-data-slice`, which is request-level rather than per-parser. Builder setters check account filters against the rules the server enforces when it builds its own filter (memcmp encoding and size, filter count, at most one data size, no `token-account-state = false`), so a bad config fails at build time instead of taking the subscription down when it is opened; `YellowstoneGrpcConfig::validate` checks the data-slice windows for order and overlap, and the source calls it before it dials. Every field defaults to the previous behaviour. `transactions_status` and `entry` stay unsupported: they are separate subscription kinds with no pipeline behind them, so nothing could consume what they delivered ([#303](https://github.com/solana-rpc/shipstern/issues/303)).
- `shipstern-core`: `InstructionShared` gained `transaction_config: Option<TransactionConfig>`, the inline compute budget that Transaction V1 (SIMD-0385) carries on the message instead of in top-level `ComputeBudget` instructions. It exposes the priority fee, compute-unit limit, loaded-accounts data-size limit, and heap size. It is `None` for Legacy and V0 transactions and for jetstream-source transactions, which are decoded from an SDK without a V1 message variant ([#304](https://github.com/solana-rpc/shipstern/pull/304) by @ultrasilicon).
- `shipstern-proc-macro`: generated account types and the `Instructions` wrapper now expose `DISCRIMINATOR` and `DISCRIMINATOR_OFFSET` constants, so consumers can build `memcmp` filters and route on discriminators without re-deriving the bytes from the IDL. The pair is a memcmp predicate: the bytes the parser compares at that offset. It is not a payload boundary, because numeric discriminators (for example SPL Governance) are re-read as the first field of the account body, so decoding still goes through `try_unpack`. No constant is emitted where the parser could not honor it: size-only discriminators, zero-length discriminators, fixed-size fields whose declared width disagrees with the decoded default bytes, and instruction names that collide after case folding ([#294](https://github.com/rpcpool/yellowstone-vixen/issues/294)).
- `shipstern-proc-macro`: the CPI event envelope is read from the IDL. An IDL that declares the self-CPI envelope on `eventNode.discriminators`, the form Carbon and `@codama/renderers-vixen-parser` emit, previously failed to build with an event discriminator collision, because every event was keyed on the first discriminator in its chain, which for an enveloped IDL is the shared envelope tag. `EVENT_PAYLOAD_OFFSET` had the mirror problem: it came from the macro arguments and defaulted to 8, so the CPI path always stripped a fixed byte count and only happened to be right for a standard Anchor tag. The macro now infers the envelope from the chain (a constant at offset 0 is the tag, the next discriminator's declared offset is the payload offset), checks that every declaring event agrees on both, rebases the remaining discriminators so the CPI and log paths share one layout, and ANDs a chain of two or more. Padded layouts round-trip because the payload offset is the declared offset rather than the tag length. Chains that cannot be honored fail the build instead of parsing arbitrarily: two constants at offset 0, overlapping ranges, a mix of constant and non-constant nodes behind a tag, an event whose only discriminator is the tag, or discriminator bytes that do not decode, which previously panicked the macro. A build-time guard also rejects an envelope tag that prefixes an instruction discriminator at offset 0 in either direction, because the parser filters any instruction whose data starts with the tag before dispatch; it checks the tag actually in use, whether from the IDL, the macro arguments, or the Anchor default. Instruction parsing is untouched ([#299](https://github.com/solana-rpc/shipstern/pull/299) by @senzenn).

### Fixed

- `shipstern-jetstream-source`: emit `SubscribeUpdateBlockMeta` and `SubscribeUpdateSlot` for filters that request them. `block_meta` and `slot` prefilters were previously bucketed into the block match list, so their filter IDs rode on `UpdateOneof::Block`. The runtime dispatches by variant, so those IDs matched no pipeline and were dropped with only a `trace!` line: block-meta and slot parsers ran to completion having handled zero updates, and `shipstern-block-coordinator`, which keys on `BlockMeta`, received none of it on the historical-replay path (delivering it is a prerequisite for driving that crate from replay, not on its own sufficient). Both messages are built from fields already carried on `BlockData::Block`. Replayed slots report `SLOT_FINALIZED`, since Old Faithful archives hold only finalized history and cannot reproduce the processed/confirmed transitions that `SlotPrefilter::filter_by_commitment = false` asks for.

## [0.8.0] - 2026-08-25

### Changed

- **Breaking**: the project is renamed from Yellowstone Vixen to Shipstern and the repository moved to `solana-rpc/shipstern`. Every crate is renamed with the `yellowstone-vixen` prefix replaced by `shipstern` (`yellowstone-vixen` → `shipstern`, `yellowstone-vixen-core` → `shipstern-core`, `yellowstone-vixen-yellowstone-grpc-source` → `shipstern-yellowstone-grpc-source`, and so on), so dependents must update their `Cargo.toml` and `use` paths. The protobuf wire packages move with it: `vixen.stream` → `shipstern.stream` and `vixen.parser.{token,bpf_loader,token_extensions}` → `shipstern.parser.{token,bpf_loader,token_extensions}`. That is the wire contract, not internal naming. The gRPC method path becomes `/shipstern.stream.ProgramStreams/Subscribe`, so clients generated from the old schemas fail with `UNIMPLEMENTED`, and the `google.protobuf.Any` type URLs in `SubscribeUpdate.parsed` become `type.googleapis.com/shipstern.parser.token.TokenAccount` and friends, so old type-URL matches stop matching without erroring. Consumers must regenerate from the new schemas. Wire-compatibility tests now pin the four package declarations and the service path, and fail on any leftover `vixen.*` declaration. Historical changelog links keep the `rpcpool/yellowstone-vixen` URL, which GitHub redirects ([#279](https://github.com/solana-rpc/shipstern/pull/279) by @kespinola).
- `shipstern-jetstream-source`: bumped `jetstreamer-firehose` and `jetstreamer-utils` from `0.5` to `0.7`. **Breaking** for struct-literal construction: `JetstreamSourceConfig` gained `reverse: bool` (default `false`, `#[serde(default)]`, clap `--reverse` in the example), which replays slots newest-first. `reverse` implies `sequential` upstream, so it also gets the bounded ripget window described under Fixed. Setting `buffer_window_bytes` with neither `sequential` nor `reverse` enabled now logs a warning, since upstream ignores the value in that mode ([#285](https://github.com/solana-rpc/shipstern/pull/285) by @senzenn).

### Fixed

- `shipstern-jetstream-source`: sequential replays could hang without emitting a slot. Upstream's default ripget window, the smaller of 4 GiB and 15% of RAM, can exceed what its own 180-second header-read timeout allows to download, so it retried forever. When `buffer_window_bytes` is unset and `sequential` (or `reverse`) is on, the source now passes `DEFAULT_SEQUENTIAL_BUFFER_WINDOW_BYTES` (256 MiB) and logs that it did; an explicit `buffer_window_bytes` still wins ([#284](https://github.com/solana-rpc/shipstern/pull/284) by @senzenn).
- `shipstern-kafka-sink` (`experimental-account-parser`): an account update is now handed only to the account parser whose program ID matches the account's owner. Previously every registered account parser was tried in turn, so an account owned by an unrelated program could be counted as a parse error and routed to another parser's fallback topic ([#283](https://github.com/solana-rpc/shipstern/pull/283) by @the-orex).
- `shipstern` runtime config: a `[buffer]` section that set `jobs` but omitted `sources-channel-size` failed to deserialize and killed the process before it connected. The `Default` impl already used `100`, but serde never consults it for a missing field. The field now carries a serde default and a clap `default_value_t`, both `100`, matching how `auto-reconnect` already behaves in the gRPC source ([#282](https://github.com/solana-rpc/shipstern/pull/282) by @senzenn).
- `shipstern-jetstream-source`: populate `Reward::commission_bps` on both reward conversion paths. The field arrived with `yellowstone-grpc-proto` 12.5 and was hardcoded to an empty string, so consumers reading it saw nothing even though `commission` was already forwarded. It is now derived from the whole-percent commission, which is lossless because the source is a `u8` percentage: a 7% commission reports `700`. Salvaged from ([#254](https://github.com/rpcpool/yellowstone-vixen/pull/254) by @the-orex), which is otherwise superseded by the 0.7.0 dependency bumps.

## [0.7.0] - 2026-07-26

### Changed

- `shipstern` runtime buffer: replaced the topograph executor with a native crossbeam-channel worker pool. Behavioral change: peak outstanding work is now `jobs` total (queued + in-flight); topograph capped running handlers at `jobs` but left the queue behind them unbounded. `jobs` bounds concurrency, so raising it only helps when the handlers are the bottleneck; with cheap handlers the producer is the limit and a higher `jobs` yields no gain. Public `Buffer` API unchanged. On shutdown the buffer waits for handlers that already started, bounded to 30 seconds, so a signal-initiated stop (SIGINT/SIGTERM) no longer cancels them part-way through; a stop additionally discards work still queued behind them, while a clean close runs the queue too. A handler that never returns is logged and abandoned rather than blocking shutdown indefinitely.
- `shipstern-jetstream-source`: bumped `jetstreamer-firehose` and `jetstreamer-utils` from `0.2` to `0.5` to track upstream Anza releases.
- **Breaking** for downstream struct-literal construction: `JetstreamSourceConfig` gained two new fields, `sequential: bool` (default `false`) and `buffer_window_bytes: Option<u64>` (default `None`), to expose the upstream `sequential` / ripget buffer-window controls. Both are `#[serde(default)]` and have clap defaults, so deserialized and CLI-built configs are unaffected; only direct struct-literal initialization needs updating.
- Bumped `yellowstone-grpc-client` from `12` to `13.1` and `yellowstone-grpc-proto` from `12` to `12.4`, picking up the client's built-in auto-reconnect support introduced in v13.1.
- Auto-reconnect on the Yellowstone gRPC source is now **on by default**. It is configured via three new `YellowstoneGrpcConfig` fields: `auto-reconnect` (bool, default `true`), `reconnect-max-retries`, and `reconnect-slot-retention`. When enabled the source uses a sturdy default backoff (10 retries, 500 ms base, 2.0× multiplier — covers outages up to ~4 minutes) instead of the client library's weaker default. Set `auto-reconnect = false` to opt out. Existing config files keep deserializing (`#[serde(default)]`), but downstream struct-literal construction of `YellowstoneGrpcConfig` must initialize the new fields. Requires the server to have `replay_stored_slots` configured for gap-free recovery.

### Added

- `SubscribeRequest` filter structs gained `cuckoo_accounts_filter` (`SubscribeRequestFilterAccounts`), `token_accounts` (`SubscribeRequestFilterTransactions`), and `cuckoo_account_include` (`SubscribeRequestFilterBlocks`) from `yellowstone-grpc-proto` 12.5. All are defaulted to `None`, preserving prior behavior.
- `Reward` gained `commission_bps` (string) from `yellowstone-grpc-proto` 12.5; defaulted to an empty string on the jetstream source's reward conversion paths.

### Fixed

- `shipstern-jetstream-source`: forward per-account block rewards in emitted `SubscribeUpdateBlock`. Previously `rewards.rewards` was hardcoded to `vec![]`, dropping fee/rent/staking/voting rewards on the historical-replay path even though `num_partitions` was forwarded. Adds `convert::keyed_rewards` performing the canonical `KeyedRewardsAndNumPartitions` → `proto::Rewards` mapping (matches `solana-storage-proto`'s `From<Reward>` encoding).

## [0.5.0] - 2025-09-15

### Added

- Exposed transaction included and required accounts using `FilterPipeline` ([#104](https://github.com/rpcpool/yellowstone-vixen/pull/104) by @fernandodeluret)
- Added Stake Pool Program parser ([#87](https://github.com/rpcpool/yellowstone-vixen/pull/87) by @aoikurokawa)
- Exposed transaction message header to shared data ([#121](https://github.com/rpcpool/yellowstone-vixen/pull/121) by @fernandodeluret)
- Added fumarole `Source` ([#111](https://github.com/rpcpool/yellowstone-vixen/pull/111) by @fernandodeluret)
- Added support for all accounts fetching with empty filter ([#124](https://github.com/rpcpool/yellowstone-vixen/pull/124) by @fernandodeluret)
- Added block subscriber to Shipstern ([#126](https://github.com/rpcpool/yellowstone-vixen/pull/126) by @Nagaprasadvr)
- Updated Shipstern metrics to receive prometheus register ([#118](https://github.com/rpcpool/yellowstone-vixen/pull/118) by @fernandodeluret)
- Documentation and example updates for 0.5 release ([#125](https://github.com/rpcpool/yellowstone-vixen/pull/125) by @kespinola)

### Changed

- Updated Raydium CPMM and Launchpad to latest program version ([#122](https://github.com/rpcpool/yellowstone-vixen/pull/122) by @fernandodeluret)
- Updated the discriminator tracing log to debug formatting ([#113](https://github.com/rpcpool/yellowstone-vixen/pull/113) by @fernandodeluret)
- Updated contribution guide ([#123](https://github.com/rpcpool/yellowstone-vixen/pull/123) by @moses7054)

### Fixed

- Return runtime error on stream error ([#112](https://github.com/rpcpool/yellowstone-vixen/pull/112) by @fernandodeluret)
- Fixed import typo in README.md ([#117](https://github.com/rpcpool/yellowstone-vixen/pull/117) by @riprsa)
- Fixed various bugs in block subscriber and related features ([#126](https://github.com/rpcpool/yellowstone-vixen/pull/126) by @Nagaprasadvr)

## [0.4.0] - 2025-07-23

### Added

- Added Meteora Pools Program parser by @sonicfromnewyoke in [#78](https://github.com/rpcpool/yellowstone-vixen/pull/78)
- Added Meteora Dynamic Bonding Curve Program parser by @sonicfromnewyoke in [#77](https://github.com/rpcpool/yellowstone-vixen/pull/77)
- Added Boop Program parser by @sonicfromnewyoke in [#76](https://github.com/rpcpool/yellowstone-vixen/pull/76)
- Added Raydium Launchpad Program parser by @sonicfromnewyoke in [#75](https://github.com/rpcpool/yellowstone-vixen/pull/75)
- Added Virtuals Program parser by @sonicfromnewyoke in [#74](https://github.com/rpcpool/yellowstone-vixen/pull/74)
- Added supported programs list & missing IDLs in parsers by @sonicfromnewyoke in [#80](https://github.com/rpcpool/yellowstone-vixen/pull/80)
- Added Meteora Vault Program parser by @sonicfromnewyoke in [#82](https://github.com/rpcpool/yellowstone-vixen/pull/82)
- Added codama-parser-generation md file by @fernandodeluret in [#89](https://github.com/rpcpool/yellowstone-vixen/pull/89)
- Added Multiple Sources by @kespinola in [#96](https://github.com/rpcpool/yellowstone-vixen/pull/96)

### Changed

- Removed Localset logic and improved Shipstern Runtime docs by @fernandodeluret in [#85](https://github.com/rpcpool/yellowstone-vixen/pull/85)
- Updated codama-parser-generation.md by @XieJunhua in [#93](https://github.com/rpcpool/yellowstone-vixen/pull/93)
- Bumped yellowstone and exposed from_slot filter by @fernandodeluret in [#91](https://github.com/rpcpool/yellowstone-vixen/pull/91)
- Updated parsers with the latest codama features by @fernandodeluret in [#88](https://github.com/rpcpool/yellowstone-vixen/pull/88)
- Exposed tx_sig & slot to raydium handler by @fernandodeluret in [#99](https://github.com/rpcpool/yellowstone-vixen/pull/99)
- Updated RaydiumAmmV4 parser to handle optional accounts by @fernandodeluret in [#98](https://github.com/rpcpool/yellowstone-vixen/pull/98)
- Updated Shipstern parsers with last Codama updates by @fernandodeluret in [#105](https://github.com/rpcpool/yellowstone-vixen/pull/105)

### Fixed

- Fixed protobuf vulnerability (RUSTSEC-2024-0437) by @aoikurokawa in [#81](https://github.com/rpcpool/yellowstone-vixen/pull/81)
- Updated example in README by @quangkeu95 in [#79](https://github.com/rpcpool/yellowstone-vixen/pull/79)

### Removed

- Removed old raydium parser from parser crate by @fernandodeluret in [#94](https://github.com/rpcpool/yellowstone-vixen/pull/94)

## [0.3.0] - 2025-05-06

### Added

- Added Kamino Limit Orders parser (https://github.com/rpcpool/yellowstone-vixen/pull/72)
- Added new set of pasers: (https://github.com/rpcpool/yellowstone-vixen/pull/70)
  - meteora-amm
  - moonshot
  - orca-whirlpool
  - pump-swaps
  - raydium-amm-v4
  - raydium-clmm
  - raydium-cpmm
- Jupiter Swaps Parser (https://github.com/rpcpool/yellowstone-vixen/pull/69)
- Meteora parser (https://github.com/rpcpool/yellowstone-vixen/pull/65)
- Pump Fun parser (https://github.com/rpcpool/yellowstone-vixen/pull/66)
- Subscribe to block_meta (https://github.com/rpcpool/yellowstone-vixen/pull/67)

### Changed

- Remove feature `orca` from `shipstern-parser` moved parser to dedicated crate `shipstern-orca-whirlpool-parser`
- Update raydium-amm-v4 discriminators strategy (https://github.com/rpcpool/yellowstone-vixen/pull/73)
- Proto generation with Codama (https://github.com/rpcpool/yellowstone-vixen/pull/68)

## [0.2.0] - 2025-04-03

### Added

- Set commitment level on grpc subscription (https://github.com/rpcpool/yellowstone-vixen/pull/58)

### Changed

- Make `AccountKeys` get method public (https://github.com/rpcpool/yellowstone-vixen/pull/60)

[Unreleased]: https://github.com/solana-rpc/shipstern/compare/v0.13.0...HEAD
[0.13.0]: https://github.com/solana-rpc/shipstern/releases/tag/v0.13.0
[0.12.0]: https://github.com/solana-rpc/shipstern/releases/tag/v0.12.0
[0.11.0]: https://github.com/solana-rpc/shipstern/releases/tag/v0.11.0
[0.10.0]: https://github.com/solana-rpc/shipstern/releases/tag/v0.10.0
[0.2.0]: https://github.com/solana-rpc/shipstern/releases/tag/v0.2.0

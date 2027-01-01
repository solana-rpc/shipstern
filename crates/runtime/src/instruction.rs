//! Helper types for parsing and dispatching instructions from transaction
//! updates.

use std::fmt::{self, Debug};

use shipstern_core::{instruction::InstructionUpdate, GetPrefilter, ParserId, TransactionUpdate};
use smallvec::SmallVec;

#[cfg(feature = "prometheus")]
use crate::metrics;
use crate::{
    filter_pipeline::transaction_matches,
    handler::{BoxPipeline, DynPipeline, PipelineErrors},
};

/// Builds the instruction tree for a transaction once and dispatches every
/// instruction to every bundled sub-pipeline.
///
/// Parsers self-filter by program id and return `ParseError::Filtered` for
/// foreign instructions, so dispatch is `O(instructions x parsers)`. Indexing by
/// [`ProgramParser::program_id`](shipstern_core::ProgramParser::program_id) would cut that.
///
pub struct InstructionPipeline(Box<[BoxPipeline<'static, InstructionUpdate>]>);

impl fmt::Debug for InstructionPipeline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("InstructionPipeline").field(&self.0).finish()
    }
}

impl InstructionPipeline {
    /// The parser ID every bundled instruction parser shares.
    ///
    /// Because the runtime collapses them into one pipeline, the runtime's
    /// filter set carries a single entry under this ID whose prefilter is the
    /// union of all of them. A filter update naming an individual instruction
    /// parser is refused as unknown; key it here instead. Parsers select their
    /// program with an include set, so merging more include keys here widens the
    /// filter for every parser.
    ///
    /// ```rust, ignore
    /// handle.update_filters(|filters| {
    ///     filters.merge(InstructionPipeline::ID, extra);
    /// })?;
    /// ```
    ///
    pub const ID: &'static str = "InstructionPipeline";

    /// Create a new instruction pipeline from a list of sub-pipelines.
    #[must_use]
    pub fn new(pipelines: Vec<BoxPipeline<'static, InstructionUpdate>>) -> Option<Self> {
        if pipelines.is_empty() {
            return None;
        }

        Some(Self(pipelines.into_boxed_slice()))
    }

    /// Handle a transaction update by dispatching its instruction updates to
    /// the sub-pipelines.
    ///
    /// # Errors
    /// Returns an error if any of the sub-pipelines return an error, or if the instruction tree
    /// does not build. A transaction that every sub-pipeline's filter rejects returns `Ok`
    /// without a build, even if it is malformed.
    pub async fn handle(&self, txn: &TransactionUpdate) -> Result<(), PipelineErrors> {
        let mut err = None;

        // Members share one server filter, so skip each one whose own filter rejects the transaction.
        let skip: SmallVec<[bool; 8]> = self
            .0
            .iter()
            .map(|pipe| {
                pipe.client_filter()
                    .is_some_and(|f| !transaction_matches(f, txn))
            })
            .collect();

        if skip.iter().all(|&skip| skip) {
            return Ok(());
        }

        let ixs = build_instructions(txn, Self::ID)?;

        // Fan every instruction (walking the full CPI tree) out to every parser;
        // parsers self-filter by program id via ParseError::Filtered. See the
        // type-level docs for cost characteristics and the indexing follow-up.
        for insn in ixs.iter().flat_map(|i| i.visit_all()) {
            for (pipe, &skip) in self.0.iter().zip(&skip) {
                if skip {
                    continue;
                }

                let res = pipe.handle_reporting_filtered(insn).await;

                #[cfg(feature = "prometheus")]
                metrics::increment_processed_updates(&res, metrics::UpdateType::Instruction);

                match res {
                    Ok(_) => (),
                    Err(PipelineErrors::AlreadyHandled(h)) => h.as_unit(),
                    Err(e) => err = Some(e.handle::<InstructionUpdate>(&pipe.id())),
                }
            }
        }

        if let Some(h) = err {
            Err(PipelineErrors::AlreadyHandled(h))
        } else {
            Ok(())
        }
    }
}

/// Builds the instruction tree. A failure counts as an instruction parsing
/// error and is logged here, so callers return it as already handled.
fn build_instructions(
    txn: &TransactionUpdate,
    id: &str,
) -> Result<Vec<InstructionUpdate>, PipelineErrors> {
    InstructionUpdate::build_from_txn(txn).map_err(|e| {
        let err = PipelineErrors::parse(e);

        #[cfg(feature = "prometheus")]
        metrics::increment_failed(&err, metrics::UpdateType::Instruction);

        PipelineErrors::AlreadyHandled(err.handle::<TransactionUpdate>(id))
    })
}

impl ParserId for InstructionPipeline {
    fn id(&self) -> std::borrow::Cow<'static, str> { Self::ID.into() }
}

impl GetPrefilter for InstructionPipeline {
    fn prefilter(&self) -> shipstern_core::Prefilter {
        self.0.iter().map(GetPrefilter::prefilter).collect()
    }
}

impl DynPipeline<TransactionUpdate> for InstructionPipeline {
    fn handle<'h>(
        &'h self,
        value: &'h TransactionUpdate,
    ) -> std::pin::Pin<Box<dyn futures_util::Future<Output = Result<(), PipelineErrors>> + Send + 'h>>
    {
        Box::pin(InstructionPipeline::handle(self, value))
    }

    // Instructions count inside `handle`; the transaction has no parser to filter it.
    fn handle_reporting_filtered<'h>(
        &'h self,
        value: &'h TransactionUpdate,
    ) -> std::pin::Pin<
        Box<dyn futures_util::Future<Output = Result<bool, PipelineErrors>> + Send + 'h>,
    > {
        Box::pin(async move {
            InstructionPipeline::handle(self, value)
                .await
                .map(|()| true)
        })
    }
}

/// Dispatches instruction updates to a single parser, rebuilding the tree on
/// each call. The runtime uses [`InstructionPipeline`]; this stays as the public
/// single-parser entry point.
///
pub struct SingleInstructionPipeline(BoxPipeline<'static, InstructionUpdate>);

impl SingleInstructionPipeline {
    /// Create a new instruction pipeline from a single sub-pipeline.
    #[must_use]
    pub fn new(pipeline: BoxPipeline<'static, InstructionUpdate>) -> Self { Self(pipeline) }

    /// Handle a transaction update by dispatching its instruction updates to
    /// its sub-pipeline.
    ///
    /// # Errors
    /// Returns an error if the inner pipeline fails.
    pub async fn handle(&self, txn: &TransactionUpdate) -> Result<(), PipelineErrors> {
        let mut err = None;
        let ixs = build_instructions(txn, &self.0.id())?;
        let pipe = &self.0;

        for insn in ixs.iter().flat_map(|i| i.visit_all()) {
            let res = pipe.handle_reporting_filtered(insn).await;

            #[cfg(feature = "prometheus")]
            metrics::increment_processed_updates(&res, metrics::UpdateType::Instruction);

            match res {
                Ok(_) => (),
                Err(PipelineErrors::AlreadyHandled(h)) => h.as_unit(),
                Err(e) => err = Some(e.handle::<InstructionUpdate>(&pipe.id())),
            }
        }

        if let Some(h) = err {
            Err(PipelineErrors::AlreadyHandled(h))
        } else {
            Ok(())
        }
    }
}

impl ParserId for SingleInstructionPipeline {
    fn id(&self) -> std::borrow::Cow<'static, str> { self.0.id() }
}

impl GetPrefilter for SingleInstructionPipeline {
    fn prefilter(&self) -> shipstern_core::Prefilter { self.0.prefilter() }
}

impl Debug for SingleInstructionPipeline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SingleInstructionPipeline")
            .field(&self.0)
            .finish()
    }
}

impl DynPipeline<TransactionUpdate> for SingleInstructionPipeline {
    fn handle<'h>(
        &'h self,
        value: &'h TransactionUpdate,
    ) -> std::pin::Pin<Box<dyn futures_util::Future<Output = Result<(), PipelineErrors>> + Send + 'h>>
    {
        Box::pin(SingleInstructionPipeline::handle(self, value))
    }

    // Instructions count inside `handle`; the transaction has no parser to filter it.
    fn handle_reporting_filtered<'h>(
        &'h self,
        value: &'h TransactionUpdate,
    ) -> std::pin::Pin<
        Box<dyn futures_util::Future<Output = Result<bool, PipelineErrors>> + Send + 'h>,
    > {
        Box::pin(async move {
            SingleInstructionPipeline::handle(self, value)
                .await
                .map(|()| true)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        borrow::Cow,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use shipstern_core::{
        instruction::InstructionUpdate, GetPrefilter, ParseError, ParseResult, Parser, Prefilter,
        Pubkey, TransactionUpdate,
    };
    use yellowstone_grpc_proto::{
        geyser::SubscribeUpdateTransactionInfo,
        solana::storage::confirmed_block::{
            CompiledInstruction, Message, MessageHeader, Transaction, TransactionStatusMeta,
        },
    };

    use super::{InstructionPipeline, PipelineErrors, SingleInstructionPipeline};
    use crate::{
        filter_pipeline::FilterPipeline,
        handler::{BoxPipeline, Handler, HandlerResult, Pipeline},
    };

    static HANDLED: AtomicUsize = AtomicUsize::new(0);

    #[derive(Debug, Clone, Copy)]
    struct FailFirstIxParser;

    impl Parser for FailFirstIxParser {
        type Input = InstructionUpdate;
        // `Parser::Output` must implement `prost::Message`; `()` is prost's empty
        // message and is all this test needs (it only asserts parse success/failure).
        type Output = ();

        fn id(&self) -> Cow<'static, str> { "test::FailFirstIxParser".into() }

        fn prefilter(&self) -> Prefilter { Prefilter::default() }

        async fn parse(&self, value: &Self::Input) -> ParseResult<Self::Output> {
            if value.data.first() == Some(&0) {
                return Err(ParseError::Other("simulated unpack failure".into()));
            }

            Ok(())
        }
    }

    #[derive(Debug, Clone, Copy)]
    struct CountingHandler;

    impl Handler<(), InstructionUpdate> for CountingHandler {
        async fn handle(&self, _value: &(), _raw: &InstructionUpdate) -> HandlerResult<()> {
            HANDLED.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    fn sample_transaction(instructions: Vec<CompiledInstruction>) -> TransactionUpdate {
        let program = [7u8; 32];
        let payer = [8u8; 32];
        let mint = [9u8; 32];

        TransactionUpdate {
            slot: 1,
            bank_id: 0,
            transaction: Some(SubscribeUpdateTransactionInfo {
                signature: vec![1; 64],
                is_vote: false,
                index: 0,
                transaction: Some(Transaction {
                    signatures: vec![vec![1; 64]],
                    message: Some(Message {
                        header: Some(MessageHeader {
                            num_required_signatures: 1,
                            num_readonly_signed_accounts: 0,
                            num_readonly_unsigned_accounts: 0,
                        }),
                        account_keys: vec![program.to_vec(), payer.to_vec(), mint.to_vec()],
                        recent_blockhash: vec![2; 32],
                        instructions,
                        versioned: false,
                        address_table_lookups: vec![],
                        config: None,
                    }),
                }),
                meta: Some(TransactionStatusMeta {
                    err: None,
                    fee: 0,
                    pre_balances: vec![0; 3],
                    post_balances: vec![0; 3],
                    inner_instructions: vec![],
                    inner_instructions_none: false,
                    log_messages: vec![],
                    log_messages_none: false,
                    pre_token_balances: vec![],
                    post_token_balances: vec![],
                    rewards: vec![],
                    loaded_writable_addresses: vec![],
                    loaded_readonly_addresses: vec![],
                    return_data: None,
                    return_data_none: true,
                    compute_units_consumed: None,
                    cost_units: None,
                }),
            }),
        }
    }

    #[tokio::test]
    async fn single_instruction_pipeline_keeps_iterating_after_parse_error() {
        HANDLED.store(0, Ordering::Relaxed);

        let txn = sample_transaction(vec![
            CompiledInstruction {
                program_id_index: 0,
                accounts: vec![1, 2],
                data: vec![0],
            },
            CompiledInstruction {
                program_id_index: 0,
                accounts: vec![1, 2],
                data: vec![1],
            },
        ]);

        let pipeline: BoxPipeline<'static, InstructionUpdate> =
            Box::new(Pipeline::new(FailFirstIxParser, [CountingHandler]));
        let single = SingleInstructionPipeline::new(pipeline);

        let result = single.handle(&txn).await;

        assert!(matches!(result, Err(PipelineErrors::AlreadyHandled(_))));
        assert_eq!(
            HANDLED.load(Ordering::Relaxed),
            1,
            "handler should still run for instructions after a parse failure"
        );
    }

    #[tokio::test]
    async fn tree_build_failure_returns_already_handled() {
        let mut txn = sample_transaction(vec![]);

        txn.transaction.as_mut().unwrap().meta = None;

        let pipeline: BoxPipeline<'static, InstructionUpdate> =
            Box::new(Pipeline::new(FailFirstIxParser, [CountingHandler]));
        let single = SingleInstructionPipeline::new(pipeline);

        // Counted inside, so a pipeline registered with `.transaction()` does not count it again.
        assert!(matches!(
            single.handle(&txn).await,
            Err(PipelineErrors::AlreadyHandled(_))
        ));
    }

    static A_COUNT: AtomicUsize = AtomicUsize::new(0);
    static B_COUNT: AtomicUsize = AtomicUsize::new(0);

    #[derive(Debug, Clone, Copy)]
    struct OkParser;

    impl Parser for OkParser {
        type Input = InstructionUpdate;
        type Output = ();

        fn id(&self) -> Cow<'static, str> { "test::OkParser".into() }

        fn prefilter(&self) -> Prefilter { Prefilter::default() }

        async fn parse(&self, _value: &Self::Input) -> ParseResult<Self::Output> { Ok(()) }
    }

    #[derive(Debug, Clone, Copy)]
    struct HandlerA;

    impl Handler<(), InstructionUpdate> for HandlerA {
        async fn handle(&self, _value: &(), _raw: &InstructionUpdate) -> HandlerResult<()> {
            A_COUNT.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    #[derive(Debug, Clone, Copy)]
    struct HandlerB;

    impl Handler<(), InstructionUpdate> for HandlerB {
        async fn handle(&self, _value: &(), _raw: &InstructionUpdate) -> HandlerResult<()> {
            B_COUNT.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    #[tokio::test]
    async fn instruction_pipeline_fans_out_to_all_bundled_parsers() {
        // Two parsers over a two-instruction transaction each handle both
        // instructions from one dispatch.
        A_COUNT.store(0, Ordering::Relaxed);
        B_COUNT.store(0, Ordering::Relaxed);

        let txn = sample_transaction(vec![
            CompiledInstruction {
                program_id_index: 0,
                accounts: vec![1, 2],
                data: vec![1],
            },
            CompiledInstruction {
                program_id_index: 0,
                accounts: vec![1, 2],
                data: vec![2],
            },
        ]);

        let a: BoxPipeline<'static, InstructionUpdate> =
            Box::new(Pipeline::new(OkParser, [HandlerA]));
        let b: BoxPipeline<'static, InstructionUpdate> =
            Box::new(Pipeline::new(OkParser, [HandlerB]));
        let bundle = InstructionPipeline::new(vec![a, b]).expect("non-empty pipeline");

        bundle.handle(&txn).await.expect("handle should succeed");

        assert_eq!(
            A_COUNT.load(Ordering::Relaxed),
            2,
            "parser A should see both instructions"
        );
        assert_eq!(
            B_COUNT.load(Ordering::Relaxed),
            2,
            "parser B should see both instructions"
        );
    }

    #[derive(Debug, Clone, Default)]
    struct Count(std::sync::Arc<AtomicUsize>);

    impl Handler<(), InstructionUpdate> for Count {
        async fn handle(&self, _value: &(), _raw: &InstructionUpdate) -> HandlerResult<()> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    /// Handler calls of a bundled `FilterPipeline` and a plain member for one instruction.
    async fn bundled_calls(user: shipstern_core::PrefilterBuilder) -> (usize, usize) {
        let (fp, plain) = (Count::default(), Count::default());
        let members: Vec<BoxPipeline<'static, InstructionUpdate>> = vec![
            Box::new(FilterPipeline::new(OkParser, [fp.clone()], user)),
            Box::new(Pipeline::new(OkParser, [plain.clone()])),
        ];
        let bundle = InstructionPipeline::new(members).expect("non-empty pipeline");
        let mut txn = sample_transaction(vec![CompiledInstruction {
            program_id_index: 0,
            accounts: vec![1, 2],
            data: vec![1],
        }]);

        if let Some(meta) = txn.transaction.as_mut().and_then(|t| t.meta.as_mut()) {
            meta.loaded_readonly_addresses.push(vec![6; 32]);
        }

        bundle.handle(&txn).await.expect("handle should succeed");

        (
            fp.0.load(Ordering::Relaxed),
            plain.0.load(Ordering::Relaxed),
        )
    }

    #[tokio::test]
    async fn bundled_filter_pipeline_skips_transactions_its_filter_rejects() {
        let include = || Prefilter::builder().transaction_accounts_include([[9u8; 32]]);
        let other_signature = shipstern_core::bs58::encode([2u8; 64]).into_string();

        assert_eq!(bundled_calls(include()).await, (1, 1));
        assert_eq!(
            bundled_calls(Prefilter::builder().transaction_accounts_include([[6u8; 32]])).await,
            (1, 1)
        );
        assert_eq!(
            bundled_calls(Prefilter::builder().transaction_accounts([[5u8; 32]])).await,
            (0, 1)
        );
        assert_eq!(
            bundled_calls(Prefilter::builder().transaction_cuckoo_accounts_include([[5u8; 32]]))
                .await,
            (0, 1)
        );
        assert_eq!(
            bundled_calls(Prefilter::builder().transaction_cuckoo_accounts_include([[9u8; 32]]))
                .await,
            (1, 1)
        );
        assert_eq!(
            bundled_calls(Prefilter::builder().transaction_accounts_include([[5u8; 32]])).await,
            (0, 1)
        );
        assert_eq!(
            bundled_calls(include().transaction_accounts_exclude([[8u8; 32]])).await,
            (0, 1)
        );
        assert_eq!(
            bundled_calls(include().transaction_vote(true)).await,
            (0, 1)
        );
        assert_eq!(
            bundled_calls(include().transaction_signature(other_signature)).await,
            (0, 1)
        );
    }

    #[tokio::test]
    async fn a_broken_transaction_fails_only_when_a_member_wants_it() {
        let txn = sample_transaction(vec![CompiledInstruction {
            program_id_index: 99,
            accounts: vec![],
            data: vec![],
        }]);
        let bundle = |include: [u8; 32]| {
            InstructionPipeline::new(vec![Box::new(FilterPipeline::new(
                OkParser,
                [CountingHandler],
                Prefilter::builder().transaction_accounts_include([include]),
            ))])
            .expect("non-empty pipeline")
        };

        assert!(bundle([9; 32]).handle(&txn).await.is_err());
        assert!(bundle([5; 32]).handle(&txn).await.is_ok());
    }

    const PROGRAM_A: [u8; 32] = [10u8; 32];
    const PROGRAM_B: [u8; 32] = [20u8; 32];

    /// A parser that filters on a single program, used to check that bundling
    /// preserves each sub-parser's prefilter.
    #[derive(Debug, Clone, Copy)]
    struct ProgramParser {
        program: [u8; 32],
        id: &'static str,
    }

    impl Parser for ProgramParser {
        type Input = InstructionUpdate;
        type Output = ();

        fn id(&self) -> Cow<'static, str> { self.id.into() }

        fn prefilter(&self) -> Prefilter {
            Prefilter::builder()
                .transaction_accounts_include([self.program])
                .build()
                .expect("valid prefilter")
        }

        async fn parse(&self, _value: &Self::Input) -> ParseResult<Self::Output> { Ok(()) }
    }

    #[test]
    fn instruction_pipeline_merges_sub_parser_prefilters() {
        // The bundle must advertise the union of every parser's prefilter, or one
        // parser's program goes unsubscribed.
        let a: BoxPipeline<'static, InstructionUpdate> = Box::new(Pipeline::new(
            ProgramParser {
                program: PROGRAM_A,
                id: "test::ProgramA",
            },
            [CountingHandler],
        ));
        let b: BoxPipeline<'static, InstructionUpdate> = Box::new(Pipeline::new(
            ProgramParser {
                program: PROGRAM_B,
                id: "test::ProgramB",
            },
            [CountingHandler],
        ));

        let bundle = InstructionPipeline::new(vec![a, b]).expect("non-empty pipeline");

        let prefilter = bundle.prefilter();
        let txn = prefilter
            .transaction
            .expect("bundled prefilter should carry a transaction filter");

        assert!(
            txn.accounts_include.contains(&Pubkey::from(PROGRAM_A)),
            "union must include program A"
        );
        assert!(
            txn.accounts_include.contains(&Pubkey::from(PROGRAM_B)),
            "union must include program B"
        );
        assert_eq!(
            txn.accounts_include.len(),
            2,
            "union must contain exactly both programs (merge must not drop either)"
        );
    }

    #[test]
    fn a_cuckoo_filter_on_one_member_does_not_narrow_the_other() {
        let plain = ProgramParser {
            program: PROGRAM_A,
            id: "test::ProgramA",
        };
        let filtered = ProgramParser {
            program: PROGRAM_B,
            id: "test::ProgramB",
        };
        let user = Prefilter::builder().transaction_cuckoo_accounts_include([[9u8; 32]]);
        let members: Vec<BoxPipeline<'static, InstructionUpdate>> = vec![
            Box::new(Pipeline::new(plain, [CountingHandler])),
            Box::new(FilterPipeline::new(filtered, [CountingHandler], user)),
        ];

        let sent = InstructionPipeline::new(members)
            .expect("non-empty pipeline")
            .prefilter()
            .transaction
            .expect("transaction prefilter");

        assert!(sent.accounts_required.is_empty());
        assert!(sent.accounts_include.contains(&Pubkey::from(PROGRAM_A)));
        assert!(sent
            .cuckoo_accounts_include
            .contains(&Pubkey::from([9u8; 32])));
    }
}

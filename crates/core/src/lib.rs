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

//! This crate provides the core components necessary for implementing parsers
//! for the `shipstern` family of crates.  This crate should be used
//! as a dependency instead of `shipstern` for crates that intend to
//! define and export Shipstern parsers as libraries without needing to access the
//! runtime functionality of Shipstern.

use std::{
    borrow::Cow,
    collections::{hash_map::Entry, HashMap, HashSet},
    fmt::{self, Debug},
    future::Future,
    str::FromStr,
    sync::Arc,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use borsh::{BorshDeserialize, BorshSerialize};
use serde::Deserialize;
use yellowstone_grpc_proto::geyser::{
    self, subscribe_request_filter_accounts_filter as wire_filter,
    subscribe_request_filter_accounts_filter_lamports as wire_lamports,
    subscribe_request_filter_accounts_filter_memcmp as wire_memcmp, CuckooFilter, SubscribeRequest,
    SubscribeRequestAccountsDataSlice, SubscribeRequestFilterAccounts,
    SubscribeRequestFilterAccountsFilter, SubscribeRequestFilterAccountsFilterLamports,
    SubscribeRequestFilterAccountsFilterMemcmp, SubscribeRequestFilterBlockFooter,
    SubscribeRequestFilterBlocks, SubscribeRequestFilterBlocksMeta, SubscribeRequestFilterSlots,
    SubscribeRequestFilterTransactions, SubscribeUpdateAccount, SubscribeUpdateAccountInfo,
    SubscribeUpdateBlock, SubscribeUpdateBlockFooter, SubscribeUpdateBlockMeta,
    SubscribeUpdateSlot, SubscribeUpdateTransaction, TokenAccountExpansionControlFlag,
};

pub extern crate bs58;

#[cfg(feature = "proto")]
pub extern crate shipstern_proto;

pub mod instruction;
pub mod log_messages;

#[cfg(feature = "proto")]
pub mod proto;

type BoxedError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// An error returned by a Shipstern parser
#[derive(Debug)]
pub enum ParseError {
    /// The parser received an undesired update and requested to skip
    /// processing for it.  No error will be logged by the Shipstern runtime, and
    /// no handlers registered to this parser will be executed.
    Filtered,
    /// No instruction discriminator matched the input data.
    DiscriminatorNotFound(String),
    /// The parser encountered an error while processing an update.
    Other(BoxedError),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Filtered => f.write_str("filtered"),
            Self::DiscriminatorNotFound(msg) => write!(f, "DiscriminatorNotFound({msg})"),
            Self::Other(e) => write!(f, "{e}"),
        }
    }
}

impl<T: Into<BoxedError>> From<T> for ParseError {
    #[inline]
    fn from(value: T) -> Self { Self::Other(value.into()) }
}

/// The result of parsing an update.
pub type ParseResult<T> = Result<T, ParseError>;

/// An account update from Yellowstone.
pub type AccountUpdate = SubscribeUpdateAccount;
/// An account update from Yellowstone.
pub type AccountUpdateInfo = SubscribeUpdateAccountInfo;
/// A transaction update from Yellowstone.
pub type TransactionUpdate = SubscribeUpdateTransaction;
/// A block meta update from Yellowstone.
pub type BlockMetaUpdate = SubscribeUpdateBlockMeta;
/// A block footer update from Yellowstone. (post Alpenglow)
pub type BlockFooterUpdate = SubscribeUpdateBlockFooter;
/// A block update from Yellowstone.
pub type BlockUpdate = SubscribeUpdateBlock;
/// A slot update from Yellowstone.
pub type SlotUpdate = SubscribeUpdateSlot;

/// Generic output type for instruction parsers that wraps shared data for all instructions
/// in the given transaction.
///
/// This is the recommended structure for an `Parser::Output` associated type, for the case that the parser
/// wants to expose the `InstructionShared` data to the `Handler`s
#[derive(Debug)]
pub struct InstructionUpdateOutput<T> {
    /// The parsed instruction.
    pub parsed_ix: T,
    /// Shared data for all instructions in the given transaction.
    pub shared_data: Arc<instruction::InstructionShared>,
}

/// A core trait that defines the parse logic for producing a parsed value from
/// a Shipstern update (typically [`AccountUpdate`], [`TransactionUpdate`], or
/// [`InstructionUpdate`](instruction::InstructionUpdate)).
pub trait Parser {
    /// The input update type for this parser.
    type Input;

    /// The type of the parsed value produced by this parser.
    /// When the `proto` feature is enabled, this type must implement `prost::Message`
    /// for protobuf serialization compatibility.
    #[cfg(feature = "proto")]
    type Output: ::prost::Message;

    /// The type of the parsed value produced by this parser.
    #[cfg(not(feature = "proto"))]
    type Output;

    /// A unique ID for this parser, used to associate it with its prefilter.
    ///
    /// Instances that output different prefilters must output different IDs. A
    /// parser with no configuration can use its fully-qualified type name.
    fn id(&self) -> Cow<'static, str>;

    /// Filter data passed to Yellowstone to coarsely narrow down updates
    /// to values parseable by this parser.
    fn prefilter(&self) -> Prefilter;

    /// Parse the given update into a parsed value.
    fn parse(&self, value: &Self::Input) -> impl Future<Output = ParseResult<Self::Output>> + Send;
}

/// A parser that parses all relevant updates for a particular program ID.
pub trait ProgramParser: Parser {
    /// The program ID that this parser is associated with.
    fn program_id(&self) -> Pubkey;
}

/// Helper trait for getting the ID of a parser.
pub trait ParserId {
    /// Get the ID of this parser, see [`Parser::id`].
    fn id(&self) -> Cow<'static, str>;
}

impl ParserId for std::convert::Infallible {
    #[inline]
    fn id(&self) -> Cow<'static, str> { match *self {} }
}

impl<T: Parser> ParserId for T {
    #[inline]
    fn id(&self) -> Cow<'static, str> { Parser::id(self) }
}

/// Helper trait for getting the prefilter of a parser.
pub trait GetPrefilter {
    /// Get the prefilter of this parser, see [`Parser::prefilter`].
    fn prefilter(&self) -> Prefilter;
}

impl GetPrefilter for std::convert::Infallible {
    #[inline]
    fn prefilter(&self) -> Prefilter { match *self {} }
}

impl<T: Parser> GetPrefilter for T {
    #[inline]
    fn prefilter(&self) -> Prefilter { Parser::prefilter(self) }
}

// TODO: why are so many fields on the prefilters and prefilter builder optional???
/// A prefilter for narrowing down the updates that a parser will receive.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Prefilter {
    /// Filters for account updates.
    pub account: Option<AccountPrefilter>,
    /// Filters for transaction updates.
    pub transaction: Option<TransactionPrefilter>,
    /// Filters for block meta updates.
    pub block_meta: Option<BlockMetaPrefilter>,
    /// Filters for block footer updates.
    pub block_footer: Option<BlockFooterPrefilter>,
    /// Filters for block updates.
    pub block: Option<BlockPrefilter>,
    /// Filters for slot updates.
    pub slot: Option<SlotPrefilter>,
}

fn merge_opt<T, F: FnOnce(&mut T, T)>(lhs: &mut Option<T>, rhs: Option<T>, f: F) {
    match (lhs.as_mut(), rhs) {
        (None, r) => *lhs = r,
        (Some(_), None) => (),
        (Some(l), Some(r)) => f(l, r),
    }
}

/// Accounts sent as one cuckoo filter. It can match keys outside the set.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct CuckooAccounts(Vec<Pubkey>);

impl CuckooAccounts {
    /// Number of distinct keys in the set.
    #[must_use]
    pub fn len(&self) -> usize { self.0.len() }

    /// Whether the set has no keys.
    #[must_use]
    pub fn is_empty(&self) -> bool { self.0.is_empty() }

    /// The keys in sorted order.
    pub fn iter(&self) -> impl Iterator<Item = &Pubkey> { self.0.iter() }

    /// The server can match a key outside the set, so a parser checks its own set.
    #[must_use]
    pub fn contains(&self, key: &Pubkey) -> bool {
        self.0.binary_search_by(|k| k.0.cmp(&key.0)).is_ok()
    }

    fn merge(&mut self, other: CuckooAccounts) {
        self.0.extend(other.0);
        self.normalize();
    }

    // Sorted so a set always builds the same bytes.
    fn normalize(&mut self) {
        self.0.sort_unstable_by_key(|key| key.0);
        self.0.dedup();
    }

    /// The filter at `capacity`, and the keys it does not hold. Near 95% load a
    /// failed insert evicts an earlier key, so only a lookup afterwards finds it.
    fn build(&self, capacity: usize) -> Option<(CuckooFilter, Vec<Pubkey>)> {
        let mut filter =
            yellowstone_grpc_proto::cuckoo::CuckooFilter::<[u8; 32]>::with_capacity(capacity)
                .ok()?;

        // The kick loop only moves fingerprints between buckets, so no key is lost
        // until an insert fails.
        let mut evicted = false;

        for key in &self.0 {
            evicted |= filter.insert(&key.0).is_err();
        }

        let missed = if evicted {
            self.0
                .iter()
                .filter(|key| !filter.contains(&key.0))
                .copied()
                .collect()
        } else {
            Vec::new()
        };

        Some(((&filter).into(), missed))
    }

    fn to_filter(&self) -> (Option<CuckooFilter>, Vec<Pubkey>) {
        if self.0.is_empty() {
            return (None, Vec::new());
        }

        // Rebuild once at 2x to keep missed keys out of the list: a server without
        // cuckoo support ignores the filter and would match only the listed keys.
        let len = self.0.len();

        if let Some((filter, missed)) = self.build(len).filter(|(_, missed)| missed.is_empty()) {
            return (Some(filter), missed);
        }

        match self.build(len.saturating_mul(2)) {
            Some((filter, missed)) => (Some(filter), missed),
            None => (None, self.0.clone()),
        }
    }
}

impl FromIterator<Pubkey> for CuckooAccounts {
    fn from_iter<I: IntoIterator<Item = Pubkey>>(iter: I) -> Self {
        let mut this = Self(iter.into_iter().collect());
        this.normalize();
        this
    }
}

/// Keys the filter does not hold go in the list, which the server matches as well.
fn wire_keys(
    keys: &HashSet<Pubkey>,
    cuckoo: &CuckooAccounts,
) -> (Vec<String>, Option<CuckooFilter>) {
    let (filter, missed) = cuckoo.to_filter();

    // The server counts the raw list against `account_max`, so list a key once.
    let list = keys
        .iter()
        .chain(missed.iter().filter(|key| !keys.contains(*key)))
        .map(ToString::to_string)
        .collect();
    (list, filter)
}

impl Prefilter {
    /// Create a new prefilter builder.
    #[inline]
    pub fn builder() -> PrefilterBuilder { PrefilterBuilder::default() }

    /// Merge another prefilter into this one, producing a prefilter that
    /// describes the union of the two.
    pub fn merge(&mut self, other: Prefilter) {
        let Self {
            account,
            transaction,
            block_meta,
            block_footer,
            block,
            slot,
        } = self;
        merge_opt(account, other.account, AccountPrefilter::merge);
        merge_opt(transaction, other.transaction, TransactionPrefilter::merge);
        merge_opt(block_meta, other.block_meta, BlockMetaPrefilter::merge);
        merge_opt(
            block_footer,
            other.block_footer,
            BlockFooterPrefilter::merge,
        );
        merge_opt(block, other.block, BlockPrefilter::merge);
        merge_opt(slot, other.slot, SlotPrefilter::merge);
    }
}

impl FromIterator<Prefilter> for Prefilter {
    fn from_iter<T: IntoIterator<Item = Prefilter>>(iter: T) -> Self {
        let mut iter = iter.into_iter();
        let Some(ret) = iter.next() else {
            return Self::default();
        };
        iter.fold(ret, |mut l, r| {
            l.merge(r);
            l
        })
    }
}

/// How the bytes of a [`AccountFilter::Memcmp`] comparison are written.
///
/// The wire accepts three encodings of the same bytes. `Bytes` is the one to
/// reach for; the string forms exist because config documents cannot carry raw
/// bytes.
///
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemcmpData {
    /// Raw bytes.
    Bytes(Vec<u8>),
    /// Base58, the encoding pubkeys and signatures already use.
    Base58(String),
    /// Base64, for data that is not key-shaped.
    Base64(String),
}

/// A lamport-balance comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LamportsCmp {
    /// Balance equals this.
    Eq(u64),
    /// Balance does not equal this.
    Ne(u64),
    /// Balance is below this.
    Lt(u64),
    /// Balance is above this.
    Gt(u64),
}

/// A comparison on an account's contents, narrowing a subscription
/// beyond the account and owner keys.
///
/// Several filters on one parser are **`ANDed`** by the server, so adding one
/// only ever narrows what that parser receives.
///
/// ```rust, ignore
/// Prefilter::builder()
///     .account_owners([spl_token::ID])
///     .account_filters([AccountFilter::DataSize(165)])
/// ```
///
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccountFilter {
    /// Compare bytes at an offset.
    Memcmp {
        /// Byte offset into the account data.
        offset: u64,
        /// The bytes to compare against.
        data: MemcmpData,
    },
    /// Match accounts whose data is exactly this many bytes.
    DataSize(u64),
    /// Match only initialized SPL token accounts.
    TokenAccountState(bool),
    /// Compare the lamport balance.
    Lamports(LamportsCmp),
}

/// A window of account data to receive instead of the whole account.
///
/// Applies to the subscription as a whole rather than to one parser, so it
/// lives on the source configuration rather than on a [`Prefilter`].
///
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct AccountsDataSlice {
    /// Byte offset to start at.
    pub offset: u64,
    /// Number of bytes to take.
    pub length: u64,
}

/// A prefilter for matching accounts.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct AccountPrefilter {
    /// The accounts that this prefilter will match.
    pub accounts: HashSet<Pubkey>,
    /// The owners that this prefilter will match.
    pub owners: HashSet<Pubkey>,
    /// Comparisons on the account contents. Several are `ANDed`, so
    /// each one narrows further. Empty means no comparison.
    pub filters: Vec<AccountFilter>,
    /// Whether to require a non-empty transaction signature on the update.
    /// `None` receives every account update, which is the default.
    pub nonempty_txn_signature: Option<bool>,
    /// Like [`Self::accounts`], sent as a cuckoo filter.
    pub cuckoo_accounts: CuckooAccounts,
}

impl AccountPrefilter {
    /// Merge another account prefilter into this one, producing a prefilter
    /// that describes the union of the two.
    pub fn merge(&mut self, other: AccountPrefilter) {
        let Self {
            accounts,
            owners,
            filters,
            nonempty_txn_signature,
            cuckoo_accounts,
        } = self;
        accounts.extend(other.accounts);
        owners.extend(other.owners);
        cuckoo_accounts.merge(other.cuckoo_accounts);

        // The server ANDs the filter list, so the union of two different lists
        // is no comparison: over-deliver and let the parser reject.
        if !same_account_filters(filters, &other.filters) {
            filters.clear();
        }

        // `None` receives everything, so it absorbs any narrower choice.
        if *nonempty_txn_signature != other.nonempty_txn_signature {
            *nonempty_txn_signature = None;
        }
    }
}

/// Compare two account filter lists as multisets.
///
/// The server `ANDs` the entries, so two lists holding the same comparisons
/// narrow identically however they are ordered. Comparing the vectors directly
/// would call a reordering a disagreement and needlessly widen the merge.
fn same_account_filters(lhs: &[AccountFilter], rhs: &[AccountFilter]) -> bool {
    if lhs.len() != rhs.len() {
        return false;
    }

    let mut counts: HashMap<&AccountFilter, isize> = HashMap::new();

    for filter in lhs {
        *counts.entry(filter).or_default() += 1;
    }

    for filter in rhs {
        let Some(count) = counts.get_mut(filter) else {
            return false;
        };

        *count -= 1;
    }

    counts.into_values().all(|count| count == 0)
}

/// A prefilter for matching transactions.
#[derive(Debug, Clone, PartialEq)]
pub struct TransactionPrefilter {
    /// The transaction **must** include at least **ONE** of these accounts. Otherwise, the transaction
    ///  won't be retrieved.
    pub accounts_include: HashSet<Pubkey>,
    /// These accounts **must** be present in the transaction.
    ///  That means if any of the accounts are not included in the transaction, the transaction
    ///  won't be retrieved.
    pub accounts_required: HashSet<Pubkey>,
    /// Transactions touching any of these are **not** retrieved.
    pub accounts_exclude: HashSet<Pubkey>,
    /// Whether to receive vote transactions. `None` receives all, which is the
    /// default.
    ///
    /// On Alpenglow, consensus votes are not transactions, so blocks hold no consensus vote
    /// transactions, and `Some(true)` matches only vote-account admin transactions.
    pub vote: Option<bool>,
    /// Receive only the transaction with this signature. `None` receives all.
    pub signature: Option<String>,
    /// Also match the account sets against token-balance owners. `None` matches account keys only.
    pub token_accounts: Option<TokenAccounts>,
    /// Filter by transaction success/failure status.
    /// - `None`: Include all transactions (required for "any" filter in Richat)
    /// - `Some(false)`: Only successful transactions (default)
    /// - `Some(true)`: Only failed transactions
    pub failed: Option<bool>,
    /// Like [`Self::accounts_include`], sent as a cuckoo filter.
    pub cuckoo_accounts_include: CuckooAccounts,
}

impl Default for TransactionPrefilter {
    fn default() -> Self {
        Self {
            accounts_include: HashSet::new(),
            accounts_exclude: HashSet::new(),
            accounts_required: HashSet::new(),
            vote: None,           // Receive vote and non-vote alike, as before
            signature: None,      // No single-signature narrowing, as before
            token_accounts: None, // Match account keys only, as before
            failed: Some(false),  // Default to successful transactions (keep original behaviour)
            cuckoo_accounts_include: CuckooAccounts::default(),
        }
    }
}

impl TransactionPrefilter {
    /// Merge another transaction prefilter into this one, producing a prefilter
    /// that describes the union of the two (consensus or all).
    pub fn merge(&mut self, other: TransactionPrefilter) {
        let Self {
            accounts_include,
            accounts_exclude,
            accounts_required,
            vote,
            signature,
            token_accounts,
            failed,
            cuckoo_accounts_include,
        } = self;

        accounts_include.extend(other.accounts_include);
        cuckoo_accounts_include.merge(other.cuckoo_accounts_include);
        accounts_required.extend(other.accounts_required);

        // Exclusion is a negation, so the union of what two prefilters receive
        // is the intersection of what they exclude: a key only one side hides
        // must still reach the other.
        accounts_exclude.retain(|key| other.accounts_exclude.contains(key));

        // Both of these narrow, so any disagreement widens to "receive all".
        if *vote != other.vote {
            *vote = None;
        }

        if *signature != other.signature {
            *signature = None;
        }

        // The wider mode also widens what exclude drops, so on disagreement
        //  the exclude set goes rather than drop what the narrower side receives.
        if *token_accounts != other.token_accounts {
            *token_accounts = match (*token_accounts, other.token_accounts) {
                (Some(TokenAccounts::All), _) | (_, Some(TokenAccounts::All)) => {
                    Some(TokenAccounts::All)
                },
                _ => Some(TokenAccounts::BalanceChanged),
            };
            accounts_exclude.clear();
        }

        // A value survives only when both sides agree; anything else accepts all.
        *failed = match (*failed, other.failed) {
            (Some(a), Some(b)) if a == b => Some(a),
            _ => None,
        };
    }
}

/// Which token-balance owners a transaction prefilter also matches its account sets against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenAccounts {
    /// Every owner of a pre or post token balance.
    All,
    /// Only owners whose balance changed or whose token account closed.
    BalanceChanged,
}

/// A prefilter for matching block metadata updates.
#[derive(Debug, Default, Clone, PartialEq, Copy)]
pub struct BlockMetaPrefilter {}

impl BlockMetaPrefilter {
    /// Merge another block metadata prefilter into this one.
    /// This function currently does nothing as the struct has no fields.
    pub fn merge(_lhs: &mut Self, _rhs: Self) {}
}

/// A prefilter for matching block footer updates. (post Alpenglow)
#[derive(Debug, Default, Clone, PartialEq, Copy)]
pub struct BlockFooterPrefilter {
    /// Also receive the vote certificates that the footer carries. Each certificate has its own
    /// slot, which is earlier than the footer slot.
    pub include_certificates: bool,
}

impl BlockFooterPrefilter {
    /// Merge another block footer prefilter into this one.
    pub fn merge(lhs: &mut Self, rhs: Self) {
        lhs.include_certificates |= rhs.include_certificates;
    }
}

/// A prefilter for matching block updates.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct BlockPrefilter {
    /// filter transactions and accounts that use any account from the list
    pub accounts_include: HashSet<Pubkey>,
    /// include all transactions
    pub include_transactions: bool,
    /// include all account updates
    pub include_accounts: bool,
    /// include all entries
    pub include_entries: bool,
    /// Like [`Self::accounts_include`], sent as a cuckoo filter.
    pub cuckoo_accounts_include: CuckooAccounts,
}

impl BlockPrefilter {
    /// Merge another block prefilter into this one.
    pub fn merge(&mut self, other: BlockPrefilter) {
        let Self {
            accounts_include,
            include_transactions,
            include_accounts,
            include_entries,
            cuckoo_accounts_include,
        } = self;

        accounts_include.extend(other.accounts_include);
        cuckoo_accounts_include.merge(other.cuckoo_accounts_include);
        *include_accounts |= other.include_accounts;
        *include_transactions |= other.include_transactions;
        *include_entries |= other.include_entries;
    }
}

/// A prefilter for matching slot updates.
#[derive(Debug, Clone, PartialEq, Copy)]
pub struct SlotPrefilter {
    /// If true (default), only receive slot updates at the connection's commitment level.
    /// If false, receive processed, confirmed and finalized. To also receive the interslot
    /// statuses (`FirstShredReceived`, `CreatedBank`, `Completed`, `Dead`), set
    /// [`Self::interslot_updates`] to `Some(true)` as well.
    pub filter_by_commitment: bool,
    /// Whether to receive the extra updates the server emits between slots.
    /// `None` leaves the server default. It has no effect while
    /// [`Self::filter_by_commitment`] is true.
    pub interslot_updates: Option<bool>,
}

impl Default for SlotPrefilter {
    fn default() -> Self {
        Self {
            filter_by_commitment: true,
            interslot_updates: None, // Leave the server default, as before
        }
    }
}

impl SlotPrefilter {
    /// Merge another slot prefilter into this one, producing a union of both filters, the more permissive wins.
    /// `filter_by_commitment` controls which slot status updates are received:
    /// - `true`: Only receive updates at the connection's commitment level
    /// - `false`: Receive processed, confirmed and finalized, plus the interslot statuses
    ///   when `interslot_updates` is `Some(true)`
    pub fn merge(lhs: &mut Self, rhs: Self) {
        lhs.filter_by_commitment = lhs.filter_by_commitment && rhs.filter_by_commitment;

        // Interslot updates only add traffic, so either side asking for them
        // wins, and an explicit request beats leaving the server default.
        lhs.interslot_updates = match (lhs.interslot_updates, rhs.interslot_updates) {
            (Some(a), Some(b)) => Some(a || b),
            (Some(want), None) | (None, Some(want)) => Some(want),
            (None, None) => None,
        };
    }
}

/// Defines `into_shipstern_pubkey(<Solana Pubkey>) -> Pubkey` and
/// `from_shipstern_pubkey(Pubkey) -> <Solana Pubkey>` for a Solana `Pubkey` type,
/// e.g. `pubkey_convert_helpers!(solana_pubkey::Pubkey);`. Core has no
/// `From` impls for it so it doesn't pin a Solana SDK version.
#[macro_export]
macro_rules! pubkey_convert_helpers {
    ($ty:ty) => {
        pub(crate) fn into_shipstern_pubkey(value: $ty) -> $crate::Pubkey {
            value.to_bytes().into()
        }

        pub(crate) fn from_shipstern_pubkey(value: $crate::Pubkey) -> $ty {
            value.into_bytes().into()
        }
    };
}

/// A 32-byte Solana public key.
///
/// This is a convenience alias for [`KeyBytes<32>`] that provides a familiar
/// name for Solana developers.
pub type Pubkey = KeyBytes<32>;

/// Protobuf wrapper for a 32-byte public key (`message PublicKey { bytes value = 1; }`).
/// Generated code stores [`Pubkey`] and converts at encode/decode time.
#[cfg(feature = "proto")]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct PublicKeyProtoWrapper {
    /// The raw bytes of the public key.
    #[prost(bytes = "vec", tag = "1")]
    pub value: Vec<u8>,
}

#[cfg(feature = "proto")]
impl PublicKeyProtoWrapper {
    /// Creates a new `PublicKeyProtoWrapper` from any type convertible to `Vec<u8>`.
    pub fn new(value: impl Into<Vec<u8>>) -> Self {
        Self {
            value: value.into(),
        }
    }
}

/// Generic wrapper for a fixed-length array of cryptographic key bytes,
/// convertible to or from a base58-encoded string.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct KeyBytes<const LEN: usize>(pub [u8; LEN]);

impl<const LEN: usize> Default for KeyBytes<LEN> {
    fn default() -> Self { Self([0u8; LEN]) }
}

impl<const LEN: usize> Debug for KeyBytes<LEN> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("KeyBytes")
            .field(&bs58::encode(self.0).into_string())
            .finish()
    }
}

impl<const LEN: usize> fmt::Display for KeyBytes<LEN> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&bs58::encode(self.0).into_string())
    }
}

impl<const LEN: usize> From<[u8; LEN]> for KeyBytes<LEN> {
    #[inline]
    fn from(value: [u8; LEN]) -> Self { Self(value) }
}

impl<const LEN: usize> From<KeyBytes<LEN>> for [u8; LEN] {
    #[inline]
    fn from(value: KeyBytes<LEN>) -> Self { value.0 }
}

impl<const LEN: usize> std::ops::Deref for KeyBytes<LEN> {
    type Target = [u8; LEN];

    fn deref(&self) -> &Self::Target { &self.0 }
}

impl<const LEN: usize> std::ops::DerefMut for KeyBytes<LEN> {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.0 }
}

impl<const LEN: usize> AsRef<[u8; LEN]> for KeyBytes<LEN> {
    fn as_ref(&self) -> &[u8; LEN] { self }
}

impl<const LEN: usize> AsMut<[u8; LEN]> for KeyBytes<LEN> {
    fn as_mut(&mut self) -> &mut [u8; LEN] { self }
}

impl<const LEN: usize> std::borrow::Borrow<[u8; LEN]> for KeyBytes<LEN> {
    fn borrow(&self) -> &[u8; LEN] { self }
}

impl<const LEN: usize> std::borrow::BorrowMut<[u8; LEN]> for KeyBytes<LEN> {
    fn borrow_mut(&mut self) -> &mut [u8; LEN] { self }
}

impl<const LEN: usize> AsRef<[u8]> for KeyBytes<LEN> {
    fn as_ref(&self) -> &[u8] { self.as_slice() }
}

impl<const LEN: usize> AsMut<[u8]> for KeyBytes<LEN> {
    fn as_mut(&mut self) -> &mut [u8] { self.as_mut_slice() }
}

impl<const LEN: usize> std::borrow::Borrow<[u8]> for KeyBytes<LEN> {
    fn borrow(&self) -> &[u8] { self.as_ref() }
}

impl<const LEN: usize> std::borrow::BorrowMut<[u8]> for KeyBytes<LEN> {
    fn borrow_mut(&mut self) -> &mut [u8] { self.as_mut() }
}

type KeyFromSliceError = std::array::TryFromSliceError;

impl<const LEN: usize> TryFrom<&[u8]> for KeyBytes<LEN> {
    type Error = KeyFromSliceError;

    #[inline]
    fn try_from(value: &[u8]) -> Result<Self, Self::Error> { value.try_into().map(Self) }
}

impl<const LEN: usize> KeyBytes<LEN> {
    /// Construct a new instance from the provided key bytes
    #[must_use]
    pub fn new(bytes: [u8; LEN]) -> Self { bytes.into() }

    /// Return the public key bytes contained in this instance
    #[must_use]
    pub fn into_bytes(self) -> [u8; LEN] { self.into() }

    /// Attempt to convert the provided byte slice to a new key byte array
    ///
    /// # Errors
    /// This function returns an error if calling `KeyBytes::try_from(slice)`
    /// returns an error.
    pub fn try_from_ref<T: AsRef<[u8]>>(key: T) -> Result<Self, KeyFromSliceError> {
        key.as_ref().try_into()
    }

    /// Compare the public key bytes contained in this array with the given byte
    /// slice
    pub fn equals_ref<T: AsRef<[u8]>>(&self, other: T) -> bool {
        self.as_slice().eq(other.as_ref())
    }
}

impl<const LEN: usize> BorshSerialize for KeyBytes<LEN> {
    fn serialize<W: std::io::Write>(&self, writer: &mut W) -> std::io::Result<()> {
        self.0.serialize(writer)
    }
}

impl<const LEN: usize> BorshDeserialize for KeyBytes<LEN> {
    fn deserialize_reader<R: std::io::Read>(reader: &mut R) -> std::io::Result<Self> {
        let bytes = <[u8; LEN]>::deserialize_reader(reader)?;
        Ok(Self(bytes))
    }
}

/// `prost::Message` impl for [`Pubkey`] (`KeyBytes<32>`).
///
/// Delegates to [`PublicKeyProtoWrapper`] so there is a single source of truth
/// for the `message PublicKey { bytes value = 1; }` wire format.
#[cfg(feature = "proto")]
impl ::prost::Message for KeyBytes<32> {
    fn encode_raw(&self, buf: &mut impl ::prost::bytes::BufMut) {
        PublicKeyProtoWrapper::new(self.0).encode_raw(buf);
    }

    fn merge_field(
        &mut self,
        tag: u32,
        wire_type: ::prost::encoding::WireType,
        buf: &mut impl ::prost::bytes::Buf,
        ctx: ::prost::encoding::DecodeContext,
    ) -> ::core::result::Result<(), ::prost::DecodeError> {
        let mut wrapper = PublicKeyProtoWrapper::new(self.0);

        wrapper.merge_field(tag, wire_type, buf, ctx)?;

        let bytes = &wrapper.value;

        if bytes.len() != 32 {
            // DecodeError::new is doc(hidden) + deprecated but explicitly intended
            // for Message implementations, which is exactly our use case.
            #[allow(deprecated)]
            return Err(::prost::DecodeError::new(
                "expected exactly 32 bytes for Pubkey",
            ));
        }

        self.0.copy_from_slice(bytes);

        Ok(())
    }

    fn encoded_len(&self) -> usize { PublicKeyProtoWrapper::new(self.0).encoded_len() }

    fn clear(&mut self) { self.0 = [0u8; 32]; }
}

/// An error that can occur when parsing a key from a base58 string.
#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum KeyFromStrError<const LEN: usize = 32> {
    /// The string was not a valid base58 string.
    #[error("Invalid base58 string")]
    Bs58(#[from] bs58::decode::Error),
    /// The parsed base58 data was not the correct length for a public key.
    #[error("Invalid key length, must be {LEN} bytes")]
    Len(#[from] std::array::TryFromSliceError),
}

impl<const LEN: usize> FromStr for KeyBytes<LEN> {
    type Err = KeyFromStrError<LEN>;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        bs58::decode(s)
            .into_vec()?
            .as_slice()
            .try_into()
            .map_err(Into::into)
    }
}

impl<const LEN: usize> TryFrom<&str> for KeyBytes<LEN> {
    type Error = KeyFromStrError<LEN>;

    fn try_from(value: &str) -> Result<Self, Self::Error> { value.parse() }
}

impl<const LEN: usize> TryFrom<String> for KeyBytes<LEN> {
    type Error = KeyFromStrError<LEN>;

    fn try_from(value: String) -> Result<Self, Self::Error> { value.parse() }
}

impl<const LEN: usize> TryFrom<Cow<'_, str>> for KeyBytes<LEN> {
    type Error = KeyFromStrError<LEN>;

    fn try_from(value: Cow<str>) -> Result<Self, Self::Error> { value.parse() }
}

impl<const LEN: usize> serde::Serialize for KeyBytes<LEN> {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        ser.serialize_str(&bs58::encode(&self.0).into_string())
    }
}

impl<'de, const LEN: usize> serde::Deserialize<'de> for KeyBytes<LEN> {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let s = <String as serde::Deserialize>::deserialize(de)?;
        let v = bs58::decode(s).into_vec().map_err(D::Error::custom)?;
        let arr: [u8; LEN] = v.try_into().map_err(|v: Vec<u8>| {
            D::Error::custom(format!(
                "KeyBytes<{LEN}>: expected {LEN} bytes, got {}",
                v.len()
            ))
        })?;
        Ok(Self(arr))
    }
}

/// An error that can occur when building a prefilter.
#[derive(Debug, Clone, thiserror::Error)]
pub enum PrefilterError {
    /// A value was already set for a field that can only be set once.
    #[error("Value already given for field {0}")]
    AlreadySet(&'static str),
    /// An error occurred while parsing a public key as a [`Pubkey`].
    #[error("Invalid pubkey {}", bs58::encode(.0).into_string())]
    BadPubkey(Vec<u8>, std::array::TryFromSliceError),
    /// A memcmp comparison carried an encoding the server would reject.
    #[error("Invalid {encoding} in memcmp data at offset {offset}: {message}")]
    BadMemcmpData {
        /// Which encoding failed to decode.
        encoding: &'static str,
        /// The offset the comparison was declared at.
        offset: u64,
        /// What the decoder said.
        message: String,
    },
    /// A memcmp comparison had nothing to compare against.
    #[error("Empty memcmp data at offset {0}, which matches every account")]
    EmptyMemcmpData(u64),
    /// A memcmp comparison carried more data than the server accepts.
    #[error("Memcmp data at offset {offset} is {len} {unit}, over the server's limit of {max}")]
    MemcmpDataTooLarge {
        /// The offset the comparison was declared at.
        offset: u64,
        /// How much data was given.
        len: usize,
        /// What the server accepts.
        max: usize,
        /// What `len` and `max` count.
        unit: &'static str,
    },
    /// More filters on one subscription than the server accepts.
    #[error("{count} account filters, over the server's limit of {max}")]
    TooManyAccountFilters {
        /// How many filters were given.
        count: usize,
        /// What the server accepts.
        max: usize,
    },
    /// More than one data size comparison, which the server refuses outright.
    #[error("Repeated data size filter, which the server accepts only once")]
    RepeatedDataSize,
    /// A token account state comparison asked for uninitialized accounts.
    #[error("Token account state may only be true; the server rejects false")]
    FalseTokenAccountState,
    /// A data slice asked for no bytes, which yields empty account data.
    #[error("Zero-length accounts data slice at offset {0}")]
    ZeroLengthDataSlice(u64),
    /// A data slice ran past the end of the offset space.
    #[error("Accounts data slice at offset {offset} overflows with length {length}")]
    DataSliceOverflow {
        /// Where the slice starts.
        offset: u64,
        /// How many bytes it asked for.
        length: u64,
    },
    /// Data slices were not given in ascending order of offset.
    #[error("Accounts data slice at offset {0} follows one at offset {1}")]
    DataSliceOutOfOrder(u64, u64),
    /// Two data slices covered some of the same bytes.
    #[error("Accounts data slice at offset {0} overlaps the one ending at {1}")]
    DataSliceOverlap(u64, u64),
}

/// Reject data over a limit, naming what was measured so the message says
/// which limit was hit.
fn check_memcmp_len(
    len: usize,
    max: usize,
    offset: u64,
    unit: &'static str,
) -> Result<(), PrefilterError> {
    if len > max {
        return Err(PrefilterError::MemcmpDataTooLarge {
            offset,
            len,
            max,
            unit,
        });
    }

    Ok(())
}

/// An initialized SPL Token or Token-2022 account, as the server tests it (`valid_account_data`):
/// <https://github.com/solana-program/token-2022/blob/4fae3ba6516db0c6e4b2fe698ba2cfdb92901b93/interface/src/state.rs#L317-L325>
fn is_initialized_token_account(data: &[u8]) -> bool {
    const MIN_ACCOUNT_LEN: usize = 165;
    // Token-2022 pads an extended account away from this length, so it is always a multisig.
    const MULTISIG_LEN: usize = 355;
    // The `AccountState` byte; 0 is uninitialized.
    const STATE_OFFSET: usize = 108;
    // Token-2022 `AccountType::Account`, right after the base layout.
    const ACCOUNT_TYPE_ACCOUNT: u8 = 2;

    let initialized = data.get(STATE_OFFSET).is_some_and(|&state| state != 0);

    match data.len() {
        MIN_ACCOUNT_LEN => initialized,
        MULTISIG_LEN => false,
        len if len > MIN_ACCOUNT_LEN => {
            initialized && data.get(MIN_ACCOUNT_LEN) == Some(&ACCOUNT_TYPE_ACCOUNT)
        },
        _ => false,
    }
}

impl MemcmpData {
    /// The bytes to compare, or `None` when the text does not decode.
    fn decode(&self) -> Option<Cow<'_, [u8]>> {
        match self {
            Self::Bytes(bytes) => Some(Cow::Borrowed(bytes)),
            Self::Base58(text) => bs58::decode(text).into_vec().ok().map(Cow::Owned),
            Self::Base64(text) => STANDARD.decode(text).ok().map(Cow::Owned),
        }
    }
}

impl AccountFilter {
    /// The longest base58 memcmp string the server accepts.
    const MAX_DATA_BASE58_SIZE: usize = 175;
    /// The longest base64 memcmp string the server accepts.
    const MAX_DATA_BASE64_SIZE: usize = 172;
    /// The most bytes a memcmp comparison may decode to.
    const MAX_DATA_SIZE: usize = 128;
    /// The most filters the server accepts on one account subscription.
    const MAX_FILTERS: usize = 4;

    /// Check that the server could act on this filter, so a bad value fails
    /// when the prefilter is built instead of when the subscription opens.
    ///
    /// The limits mirror the Yellowstone geyser plugin's. Unlike the server,
    /// an empty memcmp is refused, since a comparison on nothing is a mistake.
    ///
    /// # Errors
    ///
    /// See [`PrefilterError::BadMemcmpData`], [`PrefilterError::EmptyMemcmpData`],
    /// [`PrefilterError::MemcmpDataTooLarge`], and
    /// [`PrefilterError::FalseTokenAccountState`].
    ///
    pub fn validate(&self) -> Result<(), PrefilterError> {
        let (offset, data) = match self {
            Self::Memcmp { offset, data } => (*offset, data),
            // The server reads this as "only initialized accounts" and refuses
            // `false` outright rather than treating it as "any state".
            Self::TokenAccountState(false) => return Err(PrefilterError::FalseTokenAccountState),
            Self::TokenAccountState(true) | Self::DataSize(_) | Self::Lamports(_) => return Ok(()),
        };

        // The string limits are on the encoded form, so they are checked before
        // decoding, exactly as the server does.
        let decoded: Cow<[u8]> =
            match data {
                MemcmpData::Bytes(bytes) => Cow::Borrowed(bytes),
                MemcmpData::Base58(text) => {
                    check_memcmp_len(
                        text.len(),
                        Self::MAX_DATA_BASE58_SIZE,
                        offset,
                        "base58 characters",
                    )?;

                    Cow::Owned(bs58::decode(text).into_vec().map_err(|err| {
                        PrefilterError::BadMemcmpData {
                            encoding: "base58",
                            offset,
                            message: err.to_string(),
                        }
                    })?)
                },
                MemcmpData::Base64(text) => {
                    check_memcmp_len(
                        text.len(),
                        Self::MAX_DATA_BASE64_SIZE,
                        offset,
                        "base64 characters",
                    )?;

                    Cow::Owned(STANDARD.decode(text).map_err(|err| {
                        PrefilterError::BadMemcmpData {
                            encoding: "base64",
                            offset,
                            message: err.to_string(),
                        }
                    })?)
                },
            };

        if decoded.is_empty() {
            return Err(PrefilterError::EmptyMemcmpData(offset));
        }

        check_memcmp_len(decoded.len(), Self::MAX_DATA_SIZE, offset, "decoded bytes")?;

        Ok(())
    }

    /// Whether an account with `data` and `lamports` passes this filter, as on the server:
    /// <https://github.com/rpcpool/yellowstone-grpc/blob/b408d1fa01458b90818fc4ba99831a6b254cbf26/yellowstone-grpc-geyser/src/plugin/filter/filter.rs#L1406-L1426>
    /// A filter the server refuses, such as `TokenAccountState(false)`, matches nothing.
    #[must_use]
    pub fn matches(&self, data: &[u8], lamports: u64) -> bool {
        match self {
            Self::Memcmp {
                offset,
                data: expected,
            } => {
                let (Some(expected), Ok(start)) = (expected.decode(), usize::try_from(*offset))
                else {
                    return false;
                };

                start
                    .checked_add(expected.len())
                    .and_then(|end| data.get(start..end))
                    == Some(&expected[..])
            },
            Self::DataSize(size) => data.len() as u64 == *size,
            Self::TokenAccountState(state) => *state && is_initialized_token_account(data),
            Self::Lamports(cmp) => match *cmp {
                LamportsCmp::Eq(value) => lamports == value,
                LamportsCmp::Ne(value) => lamports != value,
                LamportsCmp::Lt(value) => lamports < value,
                LamportsCmp::Gt(value) => lamports > value,
            },
        }
    }

    /// This filter with its memcmp text decoded to [`MemcmpData::Bytes`], so a source that
    /// calls [`Self::matches`] for many accounts decodes it once. Text that does not decode stays
    /// as it is.
    #[must_use]
    pub fn decoded(&self) -> Self {
        let Self::Memcmp { offset, data } = self else {
            return self.clone();
        };

        let Some(bytes) = data.decode() else {
            return self.clone();
        };

        Self::Memcmp {
            offset: *offset,
            data: MemcmpData::Bytes(bytes.into_owned()),
        }
    }

    /// Check the list-level rules: the server's filter count limit and at most
    /// one data size. Entries that each pass [`Self::validate`] can still fail.
    ///
    /// # Errors
    ///
    /// See [`PrefilterError::TooManyAccountFilters`],
    /// [`PrefilterError::RepeatedDataSize`], and [`Self::validate`].
    ///
    pub fn validate_all(filters: &[Self]) -> Result<(), PrefilterError> {
        if filters.len() > Self::MAX_FILTERS {
            return Err(PrefilterError::TooManyAccountFilters {
                count: filters.len(),
                max: Self::MAX_FILTERS,
            });
        }

        let mut saw_data_size = false;

        for filter in filters {
            filter.validate()?;

            if matches!(filter, Self::DataSize(_)) && std::mem::replace(&mut saw_data_size, true) {
                return Err(PrefilterError::RepeatedDataSize);
            }
        }

        Ok(())
    }
}

impl AccountsDataSlice {
    /// Check that the slice would return bytes.
    ///
    /// # Errors
    ///
    /// See [`PrefilterError::ZeroLengthDataSlice`] and
    /// [`PrefilterError::DataSliceOverflow`].
    ///
    pub fn validate(&self) -> Result<(), PrefilterError> {
        if self.length == 0 {
            return Err(PrefilterError::ZeroLengthDataSlice(self.offset));
        }

        if self.offset.checked_add(self.length).is_none() {
            return Err(PrefilterError::DataSliceOverflow {
                offset: self.offset,
                length: self.length,
            });
        }

        Ok(())
    }

    /// Check the set-level rules: the server needs ascending, non-overlapping
    /// windows. Its per-deployment cap on window count can't be checked here.
    ///
    /// # Errors
    ///
    /// See [`PrefilterError::DataSliceOutOfOrder`],
    /// [`PrefilterError::DataSliceOverlap`], and [`Self::validate`].
    ///
    pub fn validate_all(slices: &[Self]) -> Result<(), PrefilterError> {
        let mut previous: Option<Self> = None;

        for slice in slices {
            slice.validate()?;

            if let Some(previous) = previous {
                if slice.offset < previous.offset {
                    return Err(PrefilterError::DataSliceOutOfOrder(
                        slice.offset,
                        previous.offset,
                    ));
                }

                let end = previous.offset + previous.length;

                if slice.offset < end {
                    return Err(PrefilterError::DataSliceOverlap(slice.offset, end));
                }
            }

            previous = Some(*slice);
        }

        Ok(())
    }
}

/// A builder for constructing a prefilter.
#[derive(Debug, Default)]
#[must_use = "Consider calling .build() on this builder"]
#[allow(clippy::struct_excessive_bools)]
pub struct PrefilterBuilder {
    error: Option<PrefilterError>,
    slots: bool,
    block_metas: bool,
    /// Matching [`BlockFooterPrefilter::include_certificates`]
    block_footers: Option<bool>,
    /// Matching [`BlockPrefilter::accounts`]
    block_accounts_include: Option<HashSet<Pubkey>>,
    /// Matching [`BlockPrefilter::include_accounts`]
    block_include_accounts: bool,
    /// Matching [`BlockPrefilter::include_transactions`]
    block_include_transactions: bool,
    /// Matching [`BlockPrefilter::include_entries`]
    block_include_entries: bool,
    /// Matching [`BlockPrefilter::cuckoo_accounts_include`]
    block_cuckoo_accounts_include: Option<CuckooAccounts>,
    /// Including all accounts
    accounts_include_all: bool,
    /// Matching [`AccountPrefilter::accounts`]
    accounts: Option<HashSet<Pubkey>>,
    /// Matching [`AccountPrefilter::account_owners`]
    account_owners: Option<HashSet<Pubkey>>,
    /// Matching [`AccountPrefilter::filters`]
    account_filters: Option<Vec<AccountFilter>>,
    /// Matching [`AccountPrefilter::nonempty_txn_signature`]
    account_nonempty_txn_signature: Option<bool>,
    /// Matching [`AccountPrefilter::cuckoo_accounts`]
    account_cuckoo: Option<CuckooAccounts>,
    /// Matching [`TransactionPrefilter::accounts_exclude`]
    transaction_accounts_exclude: Option<HashSet<Pubkey>>,
    /// Matching [`TransactionPrefilter::vote`]
    transaction_vote: Option<bool>,
    /// Matching [`TransactionPrefilter::signature`]
    transaction_signature: Option<String>,
    /// Matching [`TransactionPrefilter::token_accounts`]
    transaction_token_accounts: Option<TokenAccounts>,
    /// Matching [`SlotPrefilter::interslot_updates`]
    slot_interslot_updates: Option<bool>,
    /// Matching [`TransactionPrefilter::accounts_include`]
    transaction_accounts_include: Option<HashSet<Pubkey>>,
    /// Matching [`TransactionPrefilter::accounts_required`]
    transaction_accounts_required: Option<HashSet<Pubkey>>,
    /// Matching [`TransactionPrefilter::cuckoo_accounts_include`]
    transaction_cuckoo_accounts_include: Option<CuckooAccounts>,
}

fn set_opt<T>(opt: &mut Option<T>, field: &'static str, val: T) -> Result<(), PrefilterError> {
    if opt.is_some() {
        return Err(PrefilterError::AlreadySet(field));
    }

    *opt = Some(val);
    Ok(())
}

// TODO: if Solana ever adds Into<[u8; 32]> for Pubkey this can be simplified
fn collect_pubkeys<I: IntoIterator>(it: I) -> Result<HashSet<Pubkey>, PrefilterError>
where I::Item: AsRef<[u8]> {
    it.into_iter()
        .map(|p| {
            let p = p.as_ref();
            p.try_into()
                .map_err(|e| PrefilterError::BadPubkey(p.to_vec(), e))
        })
        .collect()
}

impl PrefilterBuilder {
    /// Build the prefilter from the given data.
    ///
    /// # Errors
    /// Returns an error if any of the fields provided are invalid.
    pub fn build(self) -> Result<Prefilter, PrefilterError> {
        let PrefilterBuilder {
            error,
            accounts_include_all,
            accounts,
            account_owners,
            slots,
            block_metas,
            block_footers,
            block_accounts_include,
            block_include_accounts,
            block_include_entries,
            block_include_transactions,
            transaction_accounts_include,
            transaction_accounts_required,
            account_filters,
            account_nonempty_txn_signature,
            transaction_accounts_exclude,
            transaction_vote,
            transaction_signature,
            transaction_token_accounts,
            slot_interslot_updates,
            account_cuckoo,
            transaction_cuckoo_accounts_include,
            block_cuckoo_accounts_include,
        } = self;
        if let Some(err) = error {
            return Err(err);
        }

        let account = AccountPrefilter {
            accounts: accounts.unwrap_or_default(),
            owners: account_owners.unwrap_or_default(),
            filters: account_filters.unwrap_or_default(),
            nonempty_txn_signature: account_nonempty_txn_signature,
            cuckoo_accounts: account_cuckoo.unwrap_or_default(),
        };

        let transaction = TransactionPrefilter {
            accounts_include: transaction_accounts_include.unwrap_or_default(),
            accounts_exclude: transaction_accounts_exclude.unwrap_or_default(),
            accounts_required: transaction_accounts_required.unwrap_or_default(),
            vote: transaction_vote,
            signature: transaction_signature,
            token_accounts: transaction_token_accounts,
            cuckoo_accounts_include: transaction_cuckoo_accounts_include.unwrap_or_default(),
            ..Default::default()
        };

        let block_meta = BlockMetaPrefilter {};

        let block = BlockPrefilter {
            accounts_include: block_accounts_include.unwrap_or_default(),
            include_accounts: block_include_accounts,
            include_transactions: block_include_transactions,
            include_entries: block_include_entries,
            cuckoo_accounts_include: block_cuckoo_accounts_include.unwrap_or_default(),
        };

        // The server sends interslot statuses only when filter_by_commitment is false.
        let slot = SlotPrefilter {
            filter_by_commitment: slot_interslot_updates != Some(true),
            interslot_updates: slot_interslot_updates,
        };

        let account = if accounts_include_all {
            // Data comparisons and the signature requirement don't depend on
            // which keys are subscribed, so they survive "all accounts".
            Some(AccountPrefilter {
                filters: account.filters,
                nonempty_txn_signature: account.nonempty_txn_signature,
                ..Default::default()
            })
        } else {
            (account != AccountPrefilter::default()).then_some(account)
        };

        Ok(Prefilter {
            account,
            transaction: (transaction != TransactionPrefilter::default()).then_some(transaction),
            block_meta: block_metas.then_some(block_meta),
            block_footer: block_footers.map(|include_certificates| BlockFooterPrefilter {
                include_certificates,
            }),
            block: (block != BlockPrefilter::default()).then_some(block),
            // `interslot_updates` alone still asks for slots. Not `!= default()`:
            // `filter_by_commitment` defaults to true, so `slots()` alone is the default.
            slot: (slots || slot != SlotPrefilter::default()).then_some(slot),
        })
    }

    fn mutate<F: FnOnce(&mut Self) -> Result<(), PrefilterError>>(mut self, f: F) -> Self {
        if self.error.is_none() {
            self.error = f(&mut self).err();
        }

        self
    }

    /// Narrow the account subscription with server-side data comparisons, which
    /// the server `ANDs`. Validated at build time; exact repeats are dropped first.
    ///
    /// Pair with [`Self::accounts`] or [`Self::account_owners`]: comparisons
    /// alone count as unfiltered, which some servers refuse.
    ///
    /// # Example
    ///
    /// ```rust, ignore
    /// Prefilter::builder()
    ///     .account_owners([spl_token::ID])
    ///     .account_filters([AccountFilter::DataSize(165)])
    /// ```
    ///
    pub fn account_filters<I: IntoIterator<Item = AccountFilter>>(self, it: I) -> Self {
        self.mutate(|this| {
            let filters: Vec<AccountFilter> =
                it.into_iter().collect::<HashSet<_>>().into_iter().collect();

            AccountFilter::validate_all(&filters)?;

            set_opt(&mut this.account_filters, "account_filters", filters)
        })
    }

    /// Receive only account updates with a transaction signature (`true`) or
    /// only those without one (`false`). Unset receives both.
    ///
    /// Pair with [`Self::accounts`] or [`Self::account_owners`]; on its own it
    /// matches every account on the cluster.
    ///
    pub fn account_nonempty_txn_signature(self, required: bool) -> Self {
        self.mutate(|this| {
            set_opt(
                &mut this.account_nonempty_txn_signature,
                "account_nonempty_txn_signature",
                required,
            )
        })
    }

    /// Like [`Self::accounts`], sent as a cuckoo filter, which can also match keys
    /// outside the set. A server without cuckoo support ignores it (a cuckoo-only
    /// filter then matches everything); one with a lower size limit rejects it.
    pub fn account_cuckoo<I: IntoIterator>(self, it: I) -> Self
    where I::Item: AsRef<[u8]> {
        self.mutate(|this| {
            set_opt(
                &mut this.account_cuckoo,
                "account_cuckoo",
                collect_pubkeys(it)?.into_iter().collect(),
            )
        })
    }

    /// Drop transactions touching any of these accounts.
    ///
    /// Exclusion wins over every other axis. Pair with
    /// [`Self::transaction_accounts_include`] or
    /// [`Self::transaction_accounts_required`]; on its own it matches every
    /// other transaction.
    ///
    pub fn transaction_accounts_exclude<I: IntoIterator>(self, it: I) -> Self
    where I::Item: AsRef<[u8]> {
        self.mutate(|this| {
            set_opt(
                &mut this.transaction_accounts_exclude,
                "transaction_accounts_exclude",
                collect_pubkeys(it)?,
            )
        })
    }

    /// Receive only vote transactions, or only non-vote ones. Unset receives both.
    ///
    /// Pair with [`Self::transaction_accounts_include`] or
    /// [`Self::transaction_accounts_required`]; on its own it matches every
    /// transaction of that kind.
    ///
    /// On Alpenglow, blocks hold no consensus vote transactions (see
    /// [`TransactionPrefilter::vote`]). Some certificates arrive in block footers; see
    /// [`Self::block_footers`].
    ///
    pub fn transaction_vote(self, vote: bool) -> Self {
        self.mutate(|this| set_opt(&mut this.transaction_vote, "transaction_vote", vote))
    }

    /// Receive only the transaction with this signature.
    pub fn transaction_signature(self, signature: impl Into<String>) -> Self {
        self.mutate(|this| {
            set_opt(
                &mut this.transaction_signature,
                "transaction_signature",
                signature.into(),
            )
        })
    }

    /// Also match the transaction account sets against token-balance owners, so a
    /// wallet matches transfers through its token accounts without listing them.
    pub fn transaction_token_accounts(self, mode: TokenAccounts) -> Self {
        self.mutate(|this| {
            set_opt(
                &mut this.transaction_token_accounts,
                "transaction_token_accounts",
                mode,
            )
        })
    }

    /// Like [`Self::transaction_accounts_include`], sent as a cuckoo filter.
    /// See [`Self::account_cuckoo`].
    pub fn transaction_cuckoo_accounts_include<I: IntoIterator>(self, it: I) -> Self
    where I::Item: AsRef<[u8]> {
        self.mutate(|this| {
            set_opt(
                &mut this.transaction_cuckoo_accounts_include,
                "transaction_cuckoo_accounts_include",
                collect_pubkeys(it)?.into_iter().collect(),
            )
        })
    }

    /// Receive the extra updates the server emits between slots, such as `CreatedBank` and
    /// `Dead`. `true` also sets [`SlotPrefilter::filter_by_commitment`] to false, because the
    /// server sends them only then. So the slot filter gets every status.
    pub fn slot_interslot_updates(self, wanted: bool) -> Self {
        self.mutate(|this| {
            set_opt(
                &mut this.slot_interslot_updates,
                "slot_interslot_updates",
                wanted,
            )
        })
    }

    /// Set prefilter will request slot updates.
    pub fn slots(self) -> Self {
        self.mutate(|this| {
            this.slots = true;
            Ok(())
        })
    }

    /// Set prefilter will request `block_metas` updates.
    pub fn block_metas(self) -> Self {
        self.mutate(|this| {
            this.block_metas = true;
            Ok(())
        })
    }

    ///
    /// Set prefilter will request block footer updates. `include_certificates` also
    /// asks for the vote certificates that each footer carries. These are for earlier
    /// slots: the final certificate is for the newest block that the producer knew as
    /// finalized, and the reward certificates are for the footer slot minus 8. Use the
    /// `slot` of each certificate.
    ///
    pub fn block_footers(self, include_certificates: bool) -> Self {
        self.mutate(|this| {
            set_opt(
                &mut this.block_footers,
                "block_footers",
                include_certificates,
            )
        })
    }

    /// Set `accounts_include_all` filter
    pub fn accounts_include_all(self) -> Self {
        self.mutate(|this| {
            this.accounts_include_all = true;
            Ok(())
        })
    }

    /// Set the accounts that this prefilter will match.
    pub fn accounts<I: IntoIterator>(self, it: I) -> Self
    where I::Item: AsRef<[u8]> {
        self.mutate(|this| set_opt(&mut this.accounts, "accounts", collect_pubkeys(it)?))
    }

    /// Set the `account_owners` that this prefilter will match.
    pub fn account_owners<I: IntoIterator>(self, it: I) -> Self
    where I::Item: AsRef<[u8]> {
        self.mutate(|this| {
            set_opt(
                &mut this.account_owners,
                "account_owners",
                collect_pubkeys(it)?,
            )
        })
    }

    /// Set the required accounts for this transaction prefilter.
    ///  The accounts set here **must** be present in the transaction.
    ///
    /// **Note:** If the transaction does not include ALL of the accounts set here, the
    /// transaction will not be retrieved.
    ///
    /// The runtime merges all instruction parsers into one filter, so required sets add up and
    /// every parser then needs every key. Select a parser's program with
    /// [`Self::transaction_accounts_include`].
    pub fn transaction_accounts<I: IntoIterator>(self, it: I) -> Self
    where I::Item: AsRef<[u8]> {
        self.mutate(|this| {
            set_opt(
                &mut this.transaction_accounts_required,
                "transaction_accounts_required",
                collect_pubkeys(it)?,
            )
        })
    }

    /// Set the included accounts for this transaction prefilter.
    ///
    /// **Note:** If the transaction does not include at least ONE of the accounts set here, the
    /// transaction will not be retrieved.
    pub fn transaction_accounts_include<I: IntoIterator>(self, it: I) -> Self
    where I::Item: AsRef<[u8]> {
        self.mutate(|this| {
            set_opt(
                &mut this.transaction_accounts_include,
                "transaction_accounts_include",
                collect_pubkeys(it)?,
            )
        })
    }

    /// Set the included accounts for this block prefilter.
    pub fn block_accounts_include<I: IntoIterator>(self, it: I) -> Self
    where I::Item: AsRef<[u8]> {
        self.mutate(|this| {
            set_opt(
                &mut this.block_accounts_include,
                "block_accounts_include",
                collect_pubkeys(it)?,
            )
        })
    }

    /// Like [`Self::block_accounts_include`], sent as a cuckoo filter.
    /// See [`Self::account_cuckoo`].
    pub fn block_cuckoo_accounts_include<I: IntoIterator>(self, it: I) -> Self
    where I::Item: AsRef<[u8]> {
        self.mutate(|this| {
            set_opt(
                &mut this.block_cuckoo_accounts_include,
                "block_cuckoo_accounts_include",
                collect_pubkeys(it)?.into_iter().collect(),
            )
        })
    }

    /// Set the `include_accounts` flag for this block prefilter.
    pub fn block_include_accounts(self) -> Self {
        self.mutate(|this| {
            this.block_include_accounts = true;
            Ok(())
        })
    }

    /// Set the `include_transactions` flag for this block prefilter.
    pub fn block_include_transactions(self) -> Self {
        self.mutate(|this| {
            this.block_include_transactions = true;
            Ok(())
        })
    }

    /// Set the `include_entries` flag for this block prefilter.
    pub fn block_include_entries(self) -> Self {
        self.mutate(|this| {
            this.block_include_entries = true;
            Ok(())
        })
    }
}

/// A collection of filters for a Shipstern subscription.
#[derive(Debug, Clone, PartialEq)]
pub struct Filters {
    /// Filters for each parser.
    pub parsers_filters: HashMap<String, Prefilter>,
}

impl Filters {
    /// Construct a new collection of filters.
    #[inline]
    #[must_use]
    pub fn new(filters: HashMap<String, Prefilter>) -> Self {
        Self {
            parsers_filters: filters,
        }
    }

    /// The prefilter registered under `parser_id`, if any.
    #[inline]
    #[must_use]
    pub fn get(&self, parser_id: &str) -> Option<&Prefilter> { self.parsers_filters.get(parser_id) }

    /// Parser IDs this set subscribes for.
    #[inline]
    pub fn parser_ids(&self) -> impl Iterator<Item = &str> {
        self.parsers_filters.keys().map(String::as_str)
    }

    /// Replace the prefilter under `parser_id`, returning the previous one.
    ///
    /// ```rust, ignore
    /// let narrower = Prefilter::builder().account_owners([mint]).build()?;
    /// filters.insert(parser.id(), narrower);
    /// ```
    ///
    #[inline]
    pub fn insert(
        &mut self,
        parser_id: impl Into<String>,
        prefilter: Prefilter,
    ) -> Option<Prefilter> {
        self.parsers_filters.insert(parser_id.into(), prefilter)
    }

    /// Union `prefilter` into the one under `parser_id`, inserting it if absent.
    ///
    /// ```rust, ignore
    /// let extra = Prefilter::builder().account_owners([new_mint]).build()?;
    /// filters.merge(parser.id(), extra);
    /// ```
    ///
    /// The union widens fields the server reads as OR and narrows ones it reads
    /// as AND: merging into an `accounts_include_all` prefilter leaves only the
    /// merged keys, and unioned `accounts_required` sets must all match. Use
    /// [`Self::insert`] to replace instead.
    ///
    pub fn merge(&mut self, parser_id: impl Into<String>, prefilter: Prefilter) {
        match self.parsers_filters.entry(parser_id.into()) {
            Entry::Occupied(mut existing) => existing.get_mut().merge(prefilter),
            Entry::Vacant(slot) => {
                slot.insert(prefilter);
            },
        }
    }

    /// Drop the prefilter under `parser_id`, so the set no longer subscribes
    /// for that parser. Returns the removed prefilter.
    #[inline]
    pub fn remove(&mut self, parser_id: &str) -> Option<Prefilter> {
        self.parsers_filters.remove(parser_id)
    }
}

///
/// Type mirroring the `CommitmentLevel` enum in the `geyser` crate but serializable.
/// Used to avoid need for custom deserialization logic.
///
/// On Alpenglow, Agave reports confirmed only when it roots a finalized block, so confirmed
/// arrives with finalized, and the real choice is processed or finalized. On RPC, a node
/// reports processed at its own notarize vote. See Agave
/// [`commitment_service.rs`](https://github.com/anza-xyz/agave/blob/v4.3.2/core/src/commitment_service.rs#L191-L202).
///
#[derive(Debug, Clone, Copy, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum CommitmentLevel {
    /// The node replayed the block. The cluster can still skip it, so a processed stream can
    /// send transactions that never land.
    Processed,
    /// On Alpenglow, arrives with finalized.
    Confirmed,
    /// The node rooted the block.
    Finalized,
}

impl From<geyser::CommitmentLevel> for CommitmentLevel {
    fn from(value: geyser::CommitmentLevel) -> Self {
        match value {
            geyser::CommitmentLevel::Processed => Self::Processed,
            geyser::CommitmentLevel::Confirmed => Self::Confirmed,
            geyser::CommitmentLevel::Finalized => Self::Finalized,
        }
    }
}

impl From<&MemcmpData> for wire_memcmp::Data {
    fn from(value: &MemcmpData) -> Self {
        match value {
            MemcmpData::Bytes(bytes) => Self::Bytes(bytes.clone()),
            MemcmpData::Base58(text) => Self::Base58(text.clone()),
            MemcmpData::Base64(text) => Self::Base64(text.clone()),
        }
    }
}

impl From<LamportsCmp> for wire_lamports::Cmp {
    fn from(value: LamportsCmp) -> Self {
        match value {
            LamportsCmp::Eq(lamports) => Self::Eq(lamports),
            LamportsCmp::Ne(lamports) => Self::Ne(lamports),
            LamportsCmp::Lt(lamports) => Self::Lt(lamports),
            LamportsCmp::Gt(lamports) => Self::Gt(lamports),
        }
    }
}

impl From<TokenAccounts> for TokenAccountExpansionControlFlag {
    fn from(value: TokenAccounts) -> Self {
        match value {
            TokenAccounts::All => Self::All,
            TokenAccounts::BalanceChanged => Self::BalanceChanged,
        }
    }
}

impl From<&AccountFilter> for SubscribeRequestFilterAccountsFilter {
    fn from(value: &AccountFilter) -> Self {
        let filter = match value {
            AccountFilter::Memcmp { offset, data } => {
                wire_filter::Filter::Memcmp(SubscribeRequestFilterAccountsFilterMemcmp {
                    offset: *offset,
                    data: Some(data.into()),
                })
            },
            AccountFilter::DataSize(size) => wire_filter::Filter::Datasize(*size),
            AccountFilter::TokenAccountState(state) => {
                wire_filter::Filter::TokenAccountState(*state)
            },
            AccountFilter::Lamports(cmp) => {
                wire_filter::Filter::Lamports(SubscribeRequestFilterAccountsFilterLamports {
                    cmp: Some((*cmp).into()),
                })
            },
        };

        Self {
            filter: Some(filter),
        }
    }
}

impl From<AccountsDataSlice> for SubscribeRequestAccountsDataSlice {
    fn from(value: AccountsDataSlice) -> Self {
        Self {
            offset: value.offset,
            length: value.length,
        }
    }
}

impl From<Filters> for SubscribeRequest {
    fn from(value: Filters) -> Self {
        SubscribeRequest {
            accounts: value
                .parsers_filters
                .iter()
                .filter_map(|(k, v)| {
                    let v = v.account.as_ref()?;
                    let (account, cuckoo) = wire_keys(&v.accounts, &v.cuckoo_accounts);

                    Some((k.clone(), SubscribeRequestFilterAccounts {
                        account,
                        owner: v.owners.iter().map(ToString::to_string).collect(),
                        filters: v.filters.iter().map(Into::into).collect(),
                        nonempty_txn_signature: v.nonempty_txn_signature,
                        cuckoo_accounts_filter: cuckoo,
                    }))
                })
                .collect(),
            slots: value
                .parsers_filters
                .iter()
                .filter_map(|(k, v)| {
                    let slot_filter = v.slot.as_ref()?;
                    Some((k.clone(), SubscribeRequestFilterSlots {
                        filter_by_commitment: Some(slot_filter.filter_by_commitment),
                        interslot_updates: slot_filter.interslot_updates,
                    }))
                })
                .collect(),
            transactions: value
                .parsers_filters
                .iter()
                .filter_map(|(k, v)| {
                    let v = v.transaction.as_ref()?;
                    let (account_include, cuckoo) =
                        wire_keys(&v.accounts_include, &v.cuckoo_accounts_include);

                    Some((k.clone(), SubscribeRequestFilterTransactions {
                        vote: v.vote,
                        failed: v.failed,
                        cuckoo_account_include: cuckoo,
                        signature: v.signature.clone(),
                        account_include,
                        account_exclude: v
                            .accounts_exclude
                            .iter()
                            .map(ToString::to_string)
                            .collect(),
                        account_required: v
                            .accounts_required
                            .iter()
                            .map(ToString::to_string)
                            .collect(),
                        token_accounts: v
                            .token_accounts
                            .map(|m| TokenAccountExpansionControlFlag::from(m).into()),
                    }))
                })
                .collect(),
            // Transaction-status and entry updates are separate subscription
            // kinds with no pipeline type behind them, so nothing could consume
            // what they delivered. Unsupported rather than unimplemented.
            transactions_status: [].into_iter().collect(),
            blocks: value
                .parsers_filters
                .iter()
                .filter_map(|(k, v)| {
                    let v = v.block.as_ref()?;
                    let (account_include, cuckoo) =
                        wire_keys(&v.accounts_include, &v.cuckoo_accounts_include);

                    Some((k.clone(), SubscribeRequestFilterBlocks {
                        account_include,
                        include_transactions: Some(v.include_transactions),
                        include_accounts: Some(v.include_accounts),
                        include_entries: Some(v.include_entries),
                        cuckoo_account_include: cuckoo,
                    }))
                })
                .collect(),
            blocks_meta: value
                .parsers_filters
                .iter()
                .filter_map(|(k, v)| {
                    v.block_meta?;
                    Some((k.clone(), SubscribeRequestFilterBlocksMeta {}))
                })
                .collect(),
            entry: [].into_iter().collect(),
            block_footer: value
                .parsers_filters
                .iter()
                .filter_map(|(k, v)| {
                    let v = v.block_footer?;
                    Some((k.clone(), SubscribeRequestFilterBlockFooter {
                        include_certificates: Some(v.include_certificates),
                    }))
                })
                .collect(),
            commitment: None,
            // Request-level rather than per-parser, so it is set by the source
            // from its configuration after this conversion.
            accounts_data_slice: vec![],
            ping: None,
            from_slot: None,
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn pubkey_deserializes_from_owned_json_value() {
        let key = Pubkey::new([7; 32]);
        let value = serde_json::json!(key.to_string());

        let parsed: Pubkey = serde_json::from_value(value).unwrap();

        assert_eq!(parsed, key);
    }

    #[test]
    fn pubkey_deserialize_rejects_wrong_length() {
        let err = serde_json::from_value::<Pubkey>(serde_json::json!("11")).unwrap_err();

        assert!(err.to_string().contains("expected 32 bytes"), "{err}");
    }

    fn owned_by(marker: u8) -> Prefilter {
        Prefilter {
            account: Some(AccountPrefilter {
                accounts: HashSet::new(),
                owners: HashSet::from([Pubkey::new([marker; 32])]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn owners_of(filters: &Filters, parser_id: &str) -> HashSet<Pubkey> {
        filters
            .get(parser_id)
            .and_then(|prefilter| prefilter.account.as_ref())
            .map(|account| account.owners.clone())
            .unwrap_or_default()
    }

    #[test]
    fn test_filters_merge_unions_into_an_existing_prefilter() {
        let mut filters = Filters::new(HashMap::from([("p".to_owned(), owned_by(1))]));

        filters.merge("p", owned_by(2));

        assert_eq!(
            owners_of(&filters, "p"),
            HashSet::from([Pubkey::new([1; 32]), Pubkey::new([2; 32])])
        );
    }

    #[test]
    fn test_filters_merge_inserts_when_absent() {
        let mut filters = Filters::new(HashMap::new());

        filters.merge("p", owned_by(1));

        assert_eq!(
            owners_of(&filters, "p"),
            HashSet::from([Pubkey::new([1; 32])])
        );
    }

    #[test]
    fn test_filters_insert_replaces_and_returns_the_previous_prefilter() {
        let mut filters = Filters::new(HashMap::from([("p".to_owned(), owned_by(1))]));

        let previous = filters.insert("p", owned_by(2));

        assert_eq!(
            previous
                .and_then(|prefilter| prefilter.account)
                .map(|a| a.owners),
            Some(HashSet::from([Pubkey::new([1; 32])]))
        );
        assert_eq!(
            owners_of(&filters, "p"),
            HashSet::from([Pubkey::new([2; 32])])
        );
    }

    /// An empty field set means "match everything" on the wire, and `merge`
    /// unions the sets, so merging one owner into a match-all leaves that owner
    /// alone subscribed. Documented on `merge` because it reads as widening and
    /// is not; `insert` is the way to replace a match-all deliberately.
    #[test]
    fn test_filters_merge_narrows_a_match_all() {
        let match_all = Prefilter {
            account: Some(AccountPrefilter::default()),
            ..Default::default()
        };

        let mut filters = Filters::new(HashMap::from([("p".to_owned(), match_all)]));

        filters.merge("p", owned_by(1));

        assert_eq!(
            owners_of(&filters, "p"),
            HashSet::from([Pubkey::new([1; 32])]),
            "merging into a match-all narrows it rather than widening"
        );
    }

    /// `accounts_required` is an AND on the wire, so unioning two required sets
    /// asks for transactions touching both rather than either. Documented on
    /// `merge` because it reads as widening and is not.
    #[test]
    fn test_filters_merge_narrows_accounts_required() {
        let requiring = |key: u8| Prefilter {
            transaction: Some(TransactionPrefilter {
                accounts_required: HashSet::from([Pubkey::new([key; 32])]),
                ..Default::default()
            }),
            ..Default::default()
        };

        let mut filters = Filters::new(HashMap::from([("p".to_owned(), requiring(1))]));

        filters.merge("p", requiring(2));

        let required = filters
            .get("p")
            .and_then(|prefilter| prefilter.transaction.as_ref())
            .map(|transaction| transaction.accounts_required.clone())
            .expect("required set must be present");

        assert_eq!(
            required,
            HashSet::from([Pubkey::new([1; 32]), Pubkey::new([2; 32])]),
            "merging required accounts asks for both, which is narrower"
        );
    }

    #[test]
    fn test_filters_remove_drops_the_parser() {
        let mut filters = Filters::new(HashMap::from([("p".to_owned(), owned_by(1))]));

        assert!(filters.remove("p").is_some());

        assert!(filters.get("p").is_none());
        assert_eq!(filters.parser_ids().count(), 0);
        assert!(filters.remove("p").is_none());
    }

    #[test]
    fn account_filter_matches_as_the_server_tests() {
        let data = [7_u8, 8, 9, 10];
        let memcmp = |offset, bytes: &[u8]| AccountFilter::Memcmp {
            offset,
            data: MemcmpData::Bytes(bytes.to_vec()),
        };

        assert!(memcmp(1, &[8, 9]).matches(&data, 0));
        assert!(!memcmp(1, &[9]).matches(&data, 0));
        assert!(!memcmp(3, &[10, 11]).matches(&data, 0), "past the end");
        assert!(!memcmp(u64::MAX, &[1]).matches(&data, 0));
        assert!(AccountFilter::Memcmp {
            offset: 0,
            data: MemcmpData::Base58(bs58::encode([7_u8, 8]).into_string()),
        }
        .matches(&data, 0));
        assert!(AccountFilter::Memcmp {
            offset: 2,
            data: MemcmpData::Base64(STANDARD.encode([9_u8, 10])),
        }
        .matches(&data, 0));

        assert!(AccountFilter::DataSize(4).matches(&data, 0));
        assert!(!AccountFilter::DataSize(5).matches(&data, 0));
        assert!(!AccountFilter::DataSize(3).matches(&data, 0));

        assert!(AccountFilter::Lamports(LamportsCmp::Gt(5)).matches(&data, 6));
        assert!(!AccountFilter::Lamports(LamportsCmp::Gt(6)).matches(&data, 6));
        assert!(!AccountFilter::Lamports(LamportsCmp::Gt(7)).matches(&data, 6));
        assert!(!AccountFilter::Lamports(LamportsCmp::Lt(5)).matches(&data, 6));
        assert!(!AccountFilter::Lamports(LamportsCmp::Lt(6)).matches(&data, 6));
        assert!(AccountFilter::Lamports(LamportsCmp::Lt(7)).matches(&data, 6));
        assert!(AccountFilter::Lamports(LamportsCmp::Ne(5)).matches(&data, 6));
        assert!(!AccountFilter::Lamports(LamportsCmp::Ne(6)).matches(&data, 6));
        assert!(AccountFilter::Lamports(LamportsCmp::Ne(7)).matches(&data, 6));
        assert!(AccountFilter::Lamports(LamportsCmp::Eq(6)).matches(&data, 6));
        assert!(!AccountFilter::Lamports(LamportsCmp::Eq(5)).matches(&data, 6));
        assert!(!AccountFilter::Lamports(LamportsCmp::Eq(7)).matches(&data, 6));
    }

    #[test]
    fn token_account_state_matches_initialized_token_accounts() {
        let state = AccountFilter::TokenAccountState(true);
        assert!(
            !state.matches(&[1_u8; 164], 0),
            "shorter than a token account"
        );

        let mut account = vec![0_u8; 165];
        assert!(!state.matches(&account, 0), "uninitialized");

        account[108] = 1;
        assert!(state.matches(&account, 0), "SPL Token account");

        account[108] = 2;
        assert!(state.matches(&account, 0), "frozen");
        account[108] = 1;
        assert!(
            !AccountFilter::TokenAccountState(false).matches(&account, 0),
            "false matches nothing"
        );

        let mut extended = account.clone();
        extended.extend_from_slice(&[2, 0, 0]);
        assert!(
            state.matches(&extended, 0),
            "Token-2022 account with extensions"
        );

        extended[165] = 1;
        assert!(!state.matches(&extended, 0), "Token-2022 mint");

        let mut uninitialized = vec![0_u8; 168];
        uninitialized[165] = 2;
        assert!(
            !state.matches(&uninitialized, 0),
            "uninitialized Token-2022 account"
        );

        let mut multisig = vec![1_u8; 355];
        multisig[165] = 2;
        assert!(!state.matches(&multisig, 0), "multisig");
    }

    fn block_prefilter(
        include_accounts: bool,
        include_transactions: bool,
        include_entries: bool,
    ) -> BlockPrefilter {
        BlockPrefilter {
            accounts_include: HashSet::new(),
            include_accounts,
            include_transactions,
            include_entries,
            cuckoo_accounts_include: CuckooAccounts::default(),
        }
    }

    fn one(prefilter: Prefilter) -> SubscribeRequest {
        Filters::new(HashMap::from([("p".to_owned(), prefilter)])).into()
    }

    fn account_with(build: fn(PrefilterBuilder) -> PrefilterBuilder) -> SubscribeRequest {
        one(
            build(Prefilter::builder().account_owners([Pubkey::new([9; 32])]))
                .build()
                .expect("prefilter must build"),
        )
    }

    #[test]
    fn block_footer_filter_keeps_certificates_on_merge() {
        let mut prefilter = Prefilter::builder()
            .block_footers(false)
            .build()
            .expect("prefilter must build");
        prefilter.merge(
            Prefilter::builder()
                .block_footers(true)
                .build()
                .expect("prefilter must build"),
        );

        assert_eq!(
            one(prefilter).block_footer["p"].include_certificates,
            Some(true)
        );
    }

    /// Every field #303 listed has to survive the conversion, so one assertion
    /// each on the built request rather than on the prefilter.
    #[test]
    fn memcmp_filter_reaches_the_request() {
        let request = account_with(|b| {
            b.account_filters([AccountFilter::Memcmp {
                offset: 8,
                data: MemcmpData::Bytes(vec![1, 2, 3]),
            }])
        });

        let filters = &request.accounts.get("p").expect("account filter").filters;

        assert_eq!(filters.len(), 1);
        assert!(matches!(
            filters[0].filter,
            Some(wire_filter::Filter::Memcmp(ref memcmp))
                if memcmp.offset == 8
                    && memcmp.data == Some(wire_memcmp::Data::Bytes(vec![1, 2, 3]))
        ));
    }

    #[test]
    fn datasize_token_state_and_lamports_reach_the_request() {
        let request = account_with(|b| {
            b.account_filters([
                AccountFilter::DataSize(165),
                AccountFilter::TokenAccountState(true),
                AccountFilter::Lamports(LamportsCmp::Gt(1_000)),
            ])
        });

        let filters = &request.accounts.get("p").expect("account filter").filters;

        // The builder collapses repeats through a set, so order is not kept.
        let has = |pred: fn(&wire_filter::Filter) -> bool| {
            filters.iter().any(|f| f.filter.as_ref().is_some_and(pred))
        };

        assert_eq!(filters.len(), 3);
        assert!(has(|f| matches!(f, wire_filter::Filter::Datasize(165))));
        assert!(has(|f| matches!(
            f,
            wire_filter::Filter::TokenAccountState(true)
        )));
        assert!(has(|f| matches!(
            f,
            wire_filter::Filter::Lamports(cmp) if cmp.cmp == Some(wire_lamports::Cmp::Gt(1_000))
        )));
    }

    #[test]
    fn nonempty_txn_signature_reaches_the_request() {
        let request = account_with(|b| b.account_nonempty_txn_signature(true));

        assert_eq!(
            request
                .accounts
                .get("p")
                .expect("account filter")
                .nonempty_txn_signature,
            Some(true)
        );
    }

    #[test]
    fn transaction_exclude_vote_and_signature_reach_the_request() {
        let prefilter = Prefilter::builder()
            .transaction_accounts_include([Pubkey::new([1; 32])])
            .transaction_accounts_exclude([Pubkey::new([2; 32])])
            .transaction_vote(false)
            .transaction_signature("sig")
            .build()
            .expect("prefilter must build");

        let request = one(prefilter);
        let transactions = request.transactions.get("p").expect("txn filter");

        assert_eq!(transactions.account_exclude, vec![
            Pubkey::new([2; 32]).to_string()
        ]);
        assert_eq!(transactions.vote, Some(false));
        assert_eq!(transactions.signature.as_deref(), Some("sig"));
    }

    #[test]
    fn transaction_token_accounts_reaches_the_request() {
        for (mode, wire) in [(TokenAccounts::All, 0), (TokenAccounts::BalanceChanged, 1)] {
            let p = Prefilter::builder()
                .transaction_token_accounts(mode)
                .build();
            let wired = one(p.expect("prefilter must build")).transactions["p"].token_accounts;
            assert_eq!(wired, Some(wire), "{mode:?}");
        }
    }

    #[test]
    fn test_cuckoo_accounts_merge_into_one_filter() {
        let with = |key: u8| {
            Prefilter::builder()
                .account_cuckoo([[key; 32]])
                .transaction_cuckoo_accounts_include([[key; 32]])
                .block_cuckoo_accounts_include([[key; 32]])
                .build()
                .unwrap()
        };
        let has = |filter: Option<&CuckooFilter>, key: u8| {
            filter.is_some_and(|filter| {
                yellowstone_grpc_proto::cuckoo::CuckooFilter::<[u8; 32]>::from(filter)
                    .contains(&[key; 32])
            })
        };

        let mut merged = with(1);
        merged.merge(with(2));
        let request = one(merged);

        assert!(request.accounts["p"].account.is_empty());
        for filter in [
            request.accounts["p"].cuckoo_accounts_filter.as_ref(),
            request.transactions["p"].cuckoo_account_include.as_ref(),
            request.blocks["p"].cuckoo_account_include.as_ref(),
        ] {
            assert!(has(filter, 1) && has(filter, 2));
        }
    }

    #[test]
    fn test_cuckoo_accounts_contains_its_keys_only() {
        let key = |b: u8| Pubkey::new([b; 32]);
        let accounts: CuckooAccounts = [key(9), key(3), key(3)].into_iter().collect();

        assert_eq!(accounts.len(), 2);
        assert!(accounts.contains(&key(3)) && accounts.contains(&key(9)));
        assert!(!accounts.contains(&key(4)));
    }

    // Building this set at `with_capacity(243)` evicts keys; the 2x rebuild holds them all.
    // 243 depends on upstream's LOAD_FACTOR 0.95, MAX_KICKS 500 and default SipHash
    // seed (yellowstone-grpc-proto 12.7.0); a change there moves the overflow point.
    #[test]
    fn test_cuckoo_accounts_track_the_keys_a_build_drops() {
        let accounts: CuckooAccounts = (0..243u16)
            .map(|i| {
                let mut key = [0u8; 32];
                key[0] = 22;
                key[1..3].copy_from_slice(&i.to_le_bytes());
                Pubkey::new(key)
            })
            .collect();
        let decode = yellowstone_grpc_proto::cuckoo::CuckooFilter::<[u8; 32]>::from;

        let (first, missed) = accounts.build(243).expect("filter must build");
        let first = decode(&first);
        assert!(!missed.is_empty(), "this set must overflow at 243");
        assert!(accounts
            .0
            .iter()
            .all(|key| first.contains(&key.0) != missed.contains(key)));

        let (list, wire) = wire_keys(&HashSet::new(), &accounts);
        let filter = decode(&wire.expect("filter must build"));
        assert!(list.is_empty() && accounts.0.iter().all(|key| filter.contains(&key.0)));
    }

    /// The server sends interslot statuses only without commitment filtering, so asking for
    /// them also turns that off.
    #[test]
    fn interslot_updates_reaches_the_request() {
        let prefilter = Prefilter::builder()
            .slots()
            .slot_interslot_updates(true)
            .build()
            .expect("prefilter must build");

        let request = one(prefilter);
        let slots = request.slots.get("p").expect("slot filter");

        assert_eq!(slots.interslot_updates, Some(true));
        assert_eq!(slots.filter_by_commitment, Some(false));
    }

    /// A caller who set only `interslot_updates` asked for slot updates as
    /// plainly as one who called `slots()`, so the setting must not be dropped
    /// on the way to the request.
    #[test]
    fn interslot_updates_alone_still_subscribes_to_slots() {
        let prefilter = Prefilter::builder()
            .slot_interslot_updates(true)
            .build()
            .expect("prefilter must build");

        assert!(
            prefilter.slot.is_some(),
            "interslot updates imply a slot subscription"
        );

        assert_eq!(
            one(prefilter)
                .slots
                .get("p")
                .expect("slot filter")
                .interslot_updates,
            Some(true)
        );
    }

    /// The defaults have to leave the wire exactly as it was before the fields
    /// existed, or every existing subscription changes shape.
    #[test]
    fn defaults_leave_the_request_unchanged() {
        let request = account_with(|b| b);
        let accounts = request.accounts.get("p").expect("account filter");

        assert!(accounts.filters.is_empty());
        assert_eq!(accounts.nonempty_txn_signature, None);
        assert!(request.accounts_data_slice.is_empty());
        assert!(request.block_footer.is_empty());

        // The account-only prefilter above leaves `transactions` and `slots`
        // empty, so the defaults on those two need their own request.
        let request = one(Prefilter::builder()
            .transaction_accounts_include([Pubkey::new([1; 32])])
            .slots()
            .build()
            .expect("prefilter must build"));

        let transactions = request.transactions.get("p").expect("txn filter");

        assert_eq!(transactions.vote, None);
        assert_eq!(transactions.signature, None);
        assert_eq!(transactions.token_accounts, None);
        assert!(transactions.account_exclude.is_empty());

        let slots = request.slots.get("p").expect("slot filter");

        assert_eq!(slots.interslot_updates, None);
        assert_eq!(slots.filter_by_commitment, Some(true));
    }

    /// `accounts_include_all` replaces the key axes, but a data comparison is
    /// orthogonal to which keys are subscribed, so dropping it would silently
    /// discard what the caller asked for.
    #[test]
    fn accounts_include_all_keeps_the_data_comparisons() {
        let prefilter = Prefilter::builder()
            .accounts_include_all()
            .account_filters([AccountFilter::DataSize(165)])
            .account_nonempty_txn_signature(true)
            .build()
            .expect("prefilter must build");

        let request = one(prefilter);
        let accounts = request.accounts.get("p").expect("account filter");

        assert!(accounts.account.is_empty(), "every key stays subscribed");
        assert!(accounts.owner.is_empty());
        assert_eq!(accounts.nonempty_txn_signature, Some(true));
        assert!(matches!(accounts.filters.as_slice(), [
            SubscribeRequestFilterAccountsFilter {
                filter: Some(wire_filter::Filter::Datasize(165)),
            }
        ]));
    }

    /// Every other `Option`-valued setter refuses a second call, so these three
    /// have to as well rather than silently overwriting.
    #[test]
    fn setting_an_option_twice_is_refused() {
        let refused = |result: Result<Prefilter, PrefilterError>, field: &str| {
            assert!(
                matches!(result, Err(PrefilterError::AlreadySet(named)) if named == field),
                "{field} must refuse a second call"
            );
        };

        refused(
            Prefilter::builder()
                .account_nonempty_txn_signature(true)
                .account_nonempty_txn_signature(false)
                .build(),
            "account_nonempty_txn_signature",
        );

        refused(
            Prefilter::builder()
                .transaction_vote(true)
                .transaction_vote(false)
                .build(),
            "transaction_vote",
        );

        refused(
            Prefilter::builder()
                .slot_interslot_updates(true)
                .slot_interslot_updates(false)
                .build(),
            "slot_interslot_updates",
        );
    }

    #[test]
    fn memcmp_validation_rejects_bad_encodings() {
        let bad_base58 = AccountFilter::Memcmp {
            offset: 0,
            data: MemcmpData::Base58("0OIl".to_owned()),
        };
        assert!(matches!(
            bad_base58.validate(),
            Err(PrefilterError::BadMemcmpData { .. })
        ));

        let empty = AccountFilter::Memcmp {
            offset: 4,
            data: MemcmpData::Bytes(vec![]),
        };
        assert!(matches!(
            empty.validate(),
            Err(PrefilterError::EmptyMemcmpData(4))
        ));

        let good = AccountFilter::Memcmp {
            offset: 0,
            data: MemcmpData::Base64("AQID".to_owned()),
        };
        assert!(good.validate().is_ok());
    }

    #[test]
    fn zero_length_data_slice_is_rejected() {
        assert!(matches!(
            AccountsDataSlice {
                offset: 3,
                length: 0
            }
            .validate(),
            Err(PrefilterError::ZeroLengthDataSlice(3))
        ));
        assert!(AccountsDataSlice {
            offset: 0,
            length: 8
        }
        .validate()
        .is_ok());
    }

    /// The server decodes base64 with a strict engine, so anything accepted
    /// here that the engine refuses would pass config load and then fail when
    /// the subscription is opened.
    #[test]
    fn base64_validation_rejects_non_canonical_encodings() {
        let memcmp = |text: &str| AccountFilter::Memcmp {
            offset: 0,
            data: MemcmpData::Base64(text.to_owned()),
        };

        assert!(memcmp("AQID").validate().is_ok(), "three bytes, no padding");
        assert!(memcmp("AQI=").validate().is_ok(), "two bytes, one pad");

        for text in ["AQI", "AQ", "AAAAA", "AQJ=", "AQID===="] {
            assert!(
                matches!(
                    memcmp(text).validate(),
                    Err(PrefilterError::BadMemcmpData {
                        encoding: "base64",
                        ..
                    })
                ),
                "{text} is not canonical base64"
            );
        }
    }

    /// The server reads this as "only initialized accounts" and refuses
    /// `false`, rather than reading it as "any state".
    #[test]
    fn false_token_account_state_is_rejected() {
        assert!(matches!(
            AccountFilter::TokenAccountState(false).validate(),
            Err(PrefilterError::FalseTokenAccountState)
        ));

        assert!(AccountFilter::TokenAccountState(true).validate().is_ok());
    }

    #[test]
    fn oversized_memcmp_data_is_rejected() {
        let memcmp = |data| AccountFilter::Memcmp { offset: 0, data };

        assert!(matches!(
            memcmp(MemcmpData::Base64(
                "A".repeat(AccountFilter::MAX_DATA_BASE64_SIZE + 4)
            ))
            .validate(),
            Err(PrefilterError::MemcmpDataTooLarge {
                unit: "base64 characters",
                max: 172,
                ..
            })
        ));

        assert!(matches!(
            memcmp(MemcmpData::Base58(
                "1".repeat(AccountFilter::MAX_DATA_BASE58_SIZE + 1)
            ))
            .validate(),
            Err(PrefilterError::MemcmpDataTooLarge {
                unit: "base58 characters",
                max: 175,
                ..
            })
        ));

        assert!(matches!(
            memcmp(MemcmpData::Bytes(vec![1; AccountFilter::MAX_DATA_SIZE + 1])).validate(),
            Err(PrefilterError::MemcmpDataTooLarge {
                unit: "decoded bytes",
                len: 129,
                max: 128,
                ..
            })
        ));

        assert!(
            memcmp(MemcmpData::Bytes(vec![1; AccountFilter::MAX_DATA_SIZE]))
                .validate()
                .is_ok()
        );
    }

    /// Two of the server's rules are about the list rather than any one entry.
    #[test]
    fn account_filter_list_limits_match_the_server() {
        let filters = [
            AccountFilter::DataSize(165),
            AccountFilter::TokenAccountState(true),
            AccountFilter::Lamports(LamportsCmp::Gt(0)),
            AccountFilter::Lamports(LamportsCmp::Lt(9)),
            AccountFilter::Lamports(LamportsCmp::Ne(3)),
        ];

        assert!(AccountFilter::validate_all(&filters[..4]).is_ok());

        assert!(matches!(
            AccountFilter::validate_all(&filters),
            Err(PrefilterError::TooManyAccountFilters { count: 5, max: 4 })
        ));

        assert!(matches!(
            AccountFilter::validate_all(&[
                AccountFilter::DataSize(165),
                AccountFilter::DataSize(82)
            ]),
            Err(PrefilterError::RepeatedDataSize)
        ));
    }

    /// A repeat must not spend a slot, or a config that fits is refused.
    #[test]
    fn duplicate_account_filters_collapse_before_the_limit() {
        // Five entries, four distinct: over the limit only by the repeat.
        let memcmp = AccountFilter::Memcmp {
            offset: 8,
            data: MemcmpData::Bytes(vec![1, 2, 3]),
        };
        let distinct = [
            memcmp.clone(),
            AccountFilter::DataSize(165),
            AccountFilter::TokenAccountState(true),
            AccountFilter::Lamports(LamportsCmp::Gt(1_000)),
        ];

        let account = Prefilter::builder()
            .account_owners([Pubkey::new([9; 32])])
            .account_filters(std::iter::once(memcmp).chain(distinct.clone()))
            .build()
            .expect("prefilter must build")
            .account
            .expect("account prefilter");

        assert_eq!(account.filters.len(), 4);
        assert!(distinct.iter().all(|f| account.filters.contains(f)));
    }

    /// The collapse runs before the limit check, never instead of it.
    #[test]
    fn dedup_does_not_lift_the_filter_limit() {
        assert!(matches!(
            Prefilter::builder()
                .account_owners([Pubkey::new([9; 32])])
                .account_filters([
                    AccountFilter::DataSize(165),
                    AccountFilter::TokenAccountState(true),
                    AccountFilter::Lamports(LamportsCmp::Gt(0)),
                    AccountFilter::Lamports(LamportsCmp::Lt(9)),
                    AccountFilter::Lamports(LamportsCmp::Ne(3)),
                ])
                .build(),
            Err(PrefilterError::TooManyAccountFilters { count: 5, max: 4 })
        ));
    }

    /// The server reads the windows as one ordered cut through the account
    /// data, so order and overlap are properties of the whole list.
    #[test]
    fn data_slices_must_be_ordered_and_disjoint() {
        let slice = |offset, length| AccountsDataSlice { offset, length };

        assert!(AccountsDataSlice::validate_all(&[slice(0, 8), slice(8, 32)]).is_ok());

        assert!(matches!(
            AccountsDataSlice::validate_all(&[slice(8, 8), slice(0, 8)]),
            Err(PrefilterError::DataSliceOutOfOrder(0, 8))
        ));

        assert!(matches!(
            AccountsDataSlice::validate_all(&[slice(0, 8), slice(4, 8)]),
            Err(PrefilterError::DataSliceOverlap(4, 8))
        ));

        assert!(matches!(
            AccountsDataSlice::validate_all(&[slice(u64::MAX, 1)]),
            Err(PrefilterError::DataSliceOverflow { .. })
        ));
    }

    /// The server ANDs the list, so the order two prefilters happened to build
    /// it in does not change what arrives and must not widen the merge.
    #[test]
    fn merging_reordered_account_filters_keeps_them() {
        let with = |filters: Vec<AccountFilter>| AccountPrefilter {
            filters,
            ..Default::default()
        };

        let size = AccountFilter::DataSize(165);
        let lamports = AccountFilter::Lamports(LamportsCmp::Gt(0));

        let mut reordered = with(vec![size.clone(), lamports.clone()]);
        reordered.merge(with(vec![lamports.clone(), size.clone()]));

        assert_eq!(
            reordered.filters,
            vec![size, lamports.clone()],
            "the same comparisons in another order narrow identically"
        );

        // Repetition still counts: these two lists do not ask for the same
        // thing, so the merge has to drop the comparison.
        let mut repeated = with(vec![lamports.clone(), lamports.clone()]);
        repeated.merge(with(vec![
            lamports,
            AccountFilter::Lamports(LamportsCmp::Lt(9)),
        ]));

        assert!(repeated.filters.is_empty());
    }

    /// The server ANDs the filter list, so two prefilters asking for different
    /// comparisons cannot both be honoured; the union has to drop the
    /// comparison and over-deliver.
    #[test]
    fn merging_different_account_filters_widens_to_none() {
        let with = |size| AccountPrefilter {
            filters: vec![AccountFilter::DataSize(size)],
            ..Default::default()
        };

        let mut lhs = with(165);
        lhs.merge(with(82));

        assert!(lhs.filters.is_empty());

        let mut same = with(165);
        same.merge(with(165));

        assert_eq!(same.filters, vec![AccountFilter::DataSize(165)]);
    }

    /// Exclusion is a negation, so the union of deliveries is the intersection
    /// of the exclude sets.
    #[test]
    fn merging_excludes_keeps_only_the_common_ones() {
        let excluding = |keys: &[u8]| TransactionPrefilter {
            accounts_exclude: keys.iter().map(|k| Pubkey::new([*k; 32])).collect(),
            ..Default::default()
        };

        let mut lhs = excluding(&[1, 2]);
        lhs.merge(excluding(&[2, 3]));

        assert_eq!(
            lhs.accounts_exclude,
            HashSet::from([Pubkey::new([2; 32])]),
            "only a key both sides exclude stays excluded"
        );
    }

    #[test]
    fn merging_token_accounts() {
        use TokenAccounts::{All, BalanceChanged};
        let with = |mode| TransactionPrefilter {
            accounts_exclude: HashSet::from([Pubkey::new([2; 32])]),
            token_accounts: mode,
            ..Default::default()
        };
        for (lhs, rhs, merged, excluded) in [
            (Some(All), Some(All), Some(All), 1),
            (None, Some(BalanceChanged), Some(BalanceChanged), 0),
            (Some(BalanceChanged), Some(All), Some(All), 0),
        ] {
            let mut a = with(lhs);
            a.merge(with(rhs));
            let got = (a.token_accounts, a.accounts_exclude.len());
            assert_eq!(got, (merged, excluded), "{lhs:?} + {rhs:?}");
        }
    }

    fn transaction_prefilter(failed: Option<bool>) -> TransactionPrefilter {
        TransactionPrefilter {
            accounts_include: HashSet::new(),
            accounts_required: HashSet::new(),
            failed,
            ..Default::default()
        }
    }

    #[test]
    fn test_transaction_prefilter_merge_failed() {
        let values = [Some(false), Some(true), None];

        for lhs in values {
            for rhs in values {
                let mut merged = transaction_prefilter(lhs);
                merged.merge(transaction_prefilter(rhs));

                let expected = if lhs == rhs { lhs } else { None };
                assert_eq!(merged.failed, expected, "{lhs:?} + {rhs:?}");
            }
        }
    }

    #[test]
    fn test_block_prefilter_merge_truth_table() {
        for lhs in [false, true] {
            for rhs in [false, true] {
                let expected = lhs || rhs;

                {
                    let mut a = block_prefilter(lhs, false, false);
                    let b = block_prefilter(rhs, false, false);
                    a.merge(b);
                    assert_eq!(
                        a.include_accounts, expected,
                        "include_accounts: {lhs} OR {rhs} should be {expected}"
                    );
                }

                {
                    let mut a = block_prefilter(false, lhs, false);
                    let b = block_prefilter(false, rhs, false);
                    a.merge(b);
                    assert_eq!(
                        a.include_transactions, expected,
                        "include_transactions: {lhs} OR {rhs} should be {expected}"
                    );
                }

                {
                    let mut a = block_prefilter(false, false, lhs);
                    let b = block_prefilter(false, false, rhs);
                    a.merge(b);
                    assert_eq!(
                        a.include_entries, expected,
                        "include_entries: {lhs} OR {rhs} should be {expected}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_block_prefilter_merge_hashset_union() {
        let key1: Pubkey = [1u8; 32].into();
        let key2: Pubkey = [2u8; 32].into();

        let mut a = BlockPrefilter {
            accounts_include: [key1].into_iter().collect(),
            include_accounts: false,
            include_transactions: false,
            include_entries: false,
            cuckoo_accounts_include: CuckooAccounts::default(),
        };

        let b = BlockPrefilter {
            accounts_include: [key2].into_iter().collect(),
            include_accounts: false,
            include_transactions: false,
            include_entries: false,
            cuckoo_accounts_include: CuckooAccounts::default(),
        };

        a.merge(b);

        assert!(
            a.accounts_include.contains(&key1),
            "key1 should be in merged set"
        );
        assert!(
            a.accounts_include.contains(&key2),
            "key2 should be in merged set"
        );
        assert_eq!(a.accounts_include.len(), 2, "merged set should have 2 keys");
    }

    #[test]
    fn test_prefilter_from_iterator_block_or_semantics() {
        let p1 = Prefilter {
            block: Some(block_prefilter(true, false, false)),
            ..Default::default()
        };
        let p2 = Prefilter {
            block: Some(block_prefilter(false, true, false)),
            ..Default::default()
        };
        let p3 = Prefilter {
            block: Some(block_prefilter(false, false, true)),
            ..Default::default()
        };

        let combined: Prefilter = [p1, p2, p3].into_iter().collect();

        let block = combined
            .block
            .expect("block prefilter should exist after collect");
        assert!(
            block.include_accounts,
            "FromIterator: include_accounts should be true"
        );
        assert!(
            block.include_transactions,
            "FromIterator: include_transactions should be true"
        );
        assert!(
            block.include_entries,
            "FromIterator: include_entries should be true"
        );
    }
}

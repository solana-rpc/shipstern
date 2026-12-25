//! Checks that the fixed-layout fast path returns what Borsh returns.

use std::fmt::Debug;

use prost::Message;
use shipstern_core::ParseResult;

/// Both bool values, an invalid bool, and the sign and high bits.
const MUTATIONS: [u8; 7] = [0x00, 0x01, 0x02, 0x7f, 0x80, 0xfe, 0xff];

/// Use at most this many offsets per input, so large accounts stay fast. The
/// 2000-byte custody fixture still gets every offset.
const MAX_OFFSETS: usize = 2048;

/// Run every check with the decoders and hook of one generated account wrapper.
/// Each extra base is valid account data, for example a real account.
macro_rules! check_layout_parity {
    ($wrapper:path $(, $base:expr)* $(,)?) => {{
        use $wrapper as Wrapper;

        layout_parity::check(
            Wrapper::try_unpack,
            Wrapper::__try_unpack_borsh,
            Wrapper::__try_unpack_layout,
            Wrapper::__LAYOUT_ACCOUNTS,
            vec![$($base),*],
        );
    }};
}

pub(crate) use check_layout_parity;

type Decode<T> = fn(&[u8]) -> ParseResult<T>;

pub fn check<T: Message + Debug>(
    try_unpack: Decode<T>,
    borsh: Decode<T>,
    layout: Decode<T>,
    accounts: &[(&str, usize, usize, &[u8])],
    extra: Vec<Vec<u8>>,
) {
    assert!(!accounts.is_empty(), "no account has a fixed layout");

    // An empty body decodes the same on any path, so it checks no read.
    assert!(
        accounts
            .iter()
            .any(|(_, len, offset, disc)| *len > offset + disc.len()),
        "every fixed account has an empty body"
    );

    // A zeroed body is valid for every field: false, tag 0, prefix 0 (None).
    let zeroed = accounts.iter().map(|(name, len, offset, disc)| {
        let mut data = vec![0u8; *len];
        data[*offset..offset + disc.len()].copy_from_slice(disc);

        (name.to_string(), Some(*name), data)
    });
    let extra = extra
        .into_iter()
        .enumerate()
        .map(|(i, data)| (format!("extra base {i}"), None, data));

    for (name, account, base) in zeroed.chain(extra) {
        // The fast path must accept a valid input, or it never runs.
        let expected =
            borsh(&base).unwrap_or_else(|e| panic!("{name}: Borsh rejects the base: {e}"));

        // An earlier arm can match the same bytes, and then this checks another account.
        if let Some(account) = account {
            let decoded = format!("{expected:?}");
            assert!(
                decoded.contains(&format!("account: {account}(")),
                "{name}: the base decodes as {decoded}"
            );
        }

        let fast = layout(&base).unwrap_or_else(|e| panic!("{name}: layout rejects the base: {e}"));
        assert_same(&expected, &fast);

        for input in inputs(&base) {
            compare(try_unpack, borsh, layout, &input);
        }
    }
}

/// Truncations, trailing bytes, and single-byte changes.
fn inputs(base: &[u8]) -> impl Iterator<Item = Vec<u8>> + '_ {
    let stride = base.len().div_ceil(MAX_OFFSETS).max(1);

    let lengths = (0..base.len())
        .step_by(stride)
        .chain(base.len().checked_sub(1));
    let truncated = lengths.map(|len| base[..len].to_vec());
    let trailing = std::iter::once([base, &[0xaa; 7]].concat());
    let changed = (0..base.len()).step_by(stride).flat_map(move |at| {
        MUTATIONS
            .iter()
            .filter(move |&&value| base[at] != value)
            .map(move |&value| {
                let mut data = base.to_vec();
                data[at] = value;
                data
            })
    });

    truncated.chain(trailing).chain(changed)
}

pub fn compare<T: Message + Debug>(
    try_unpack: Decode<T>,
    borsh: Decode<T>,
    layout: Decode<T>,
    input: &[u8],
) {
    let expected = borsh(input);

    // The parser gives Borsh's value and Borsh's error.
    match (&expected, try_unpack(input)) {
        (Ok(expected), Ok(actual)) => assert_same(expected, &actual),
        (Err(expected), Err(actual)) => assert_eq!(expected.to_string(), actual.to_string()),
        (expected, actual) => panic!(
            "try_unpack {actual:?}, Borsh {expected:?}, input {}",
            hex::encode(input)
        ),
    }

    // Alone, the fast path accepts exactly what Borsh accepts.
    match (&expected, layout(input)) {
        (Ok(expected), Ok(actual)) => assert_same(expected, &actual),
        (Err(_), Err(_)) => {},
        (expected, actual) => panic!(
            "layout {actual:?}, Borsh {expected:?}, input {}",
            hex::encode(input)
        ),
    }
}

/// `PartialEq` fails on two equal NaN floats, so compare the encoded bytes.
/// Also compare `Debug`: proto3 encoding skips -0.0 the same as 0.0.
fn assert_same<T: Message + Debug>(expected: &T, actual: &T) {
    assert_eq!(expected.encode_to_vec(), actual.encode_to_vec());
    assert_eq!(format!("{expected:?}"), format!("{actual:?}"));
}

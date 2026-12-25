use prost::Message;
use shipstern_proc_macro::include_shipstern_parser;

mod layout_parity;

use layout_parity::check_layout_parity;

// One account with every read kind the fixed layout supports.
include_shipstern_parser!("../idls/fixed_layout.json");

// Fixed accounts in IDLs that no other parity test here checks.
include_shipstern_parser!("../idls/dca.json");
include_shipstern_parser!("../idls/invite_escrow.json");
include_shipstern_parser!("../idls/limit_order_v2.json");
include_shipstern_parser!("../idls/truncation_guards.json");

/// Non-zero values, `Some` options and non-zero enum tags, so the reads take
/// the branches that a zeroed body skips.
fn every_read() -> fixed_layout::EveryRead {
    use fixed_layout::*;

    EveryRead {
        flag: true,
        small: 0xfe,
        tiny: -3,
        half: 0xbeef,
        signed_half: -1234,
        word: 0xdead_beef,
        signed_word: -5,
        long: u64::MAX - 1,
        signed_long: i64::MIN + 1,
        wide: u128::MAX / 3,
        signed_wide: i128::MIN / 7,
        ratio: f32::from_bits(0x7fc0_0001),
        precise: f64::from_bits(0x7ff8_0000_0000_0001),
        owner: Pubkey::from([7; 32]),
        tag: vec![1, 2, 3],
        skipped: 0x0bad_cafe,
        no_bytes: NoBytes {
            empty: Empty {},
            items: vec![],
            data: vec![],
        },
        point: Point { x: -2, y: 9 },
        side: Side {
            kind: side::Kind::Ask(SideAsk {}),
        },
        mode: BeMode {
            kind: be_mode::Kind::Cap(BeModeCap {
                item_0: 0x0102_0304,
            }),
        },
        signed: SignedTag {
            kind: signed_tag::Kind::C(SignedTagC {}),
        },
        wide_tag: WideTag {
            kind: wide_tag::Kind::One(WideTagOne { on: true }),
        },
        short: ShortTag {
            kind: short_tag::Kind::Y(ShortTagY {}),
        },
        pair: EveryReadPairTuple {
            item_0: 5,
            item_1: true,
        },
        points: vec![Point { x: 1, y: -1 }, Point {
            x: i16::MIN,
            y: i8::MAX,
        }],
        flags: vec![true, false, true],
        keys: vec![Pubkey::from([1; 32]), Pubkey::from([2; 32])],
        ratios: vec![f32::INFINITY, 1.5],
        blobs: vec![vec![9, 8], vec![7, 6]],
        sides: vec![
            Side {
                kind: side::Kind::Bid(SideBid {}),
            },
            Side {
                kind: side::Kind::Ask(SideAsk {}),
            },
        ],
        maybe_long: Some(42),
        maybe_key: Some(Pubkey::from([3; 32])),
        maybe_big: Some(0x0a0b),
        maybe_short: Some(Point { x: 3, y: 4 }),
        maybe_ratio: Some(f32::NAN),
        maybe_blob: Some(vec![4, 3, 2, 1]),
        maybe_float_prefix: Some(200),
        maybe_each: vec![
            EveryReadMaybeEachInner { items: Some(1) },
            EveryReadMaybeEachInner { items: None },
        ],
    }
}

#[test]
fn every_read_kind_matches_borsh() {
    let value = every_read();
    let mut data = vec![0xfa];
    borsh::to_writer(&mut data, &value).expect("serialize");

    let parsed = fixed_layout::FixedLayoutAccount::try_unpack(&data).expect("decode");
    let fixed_layout::account::Account::EveryRead(parsed) = parsed.account else {
        panic!("wrong account: {parsed:?}");
    };
    assert_eq!(parsed.encode_to_vec(), value.encode_to_vec());

    check_layout_parity!(fixed_layout::FixedLayoutAccount, data);
}

/// Every value at every byte of `every_read()`. The parity sample tries 7 values per byte,
/// so it misses an out-of-range tag or prefix value such as 3.
#[test]
fn every_byte_value_matches_borsh() {
    use fixed_layout::FixedLayoutAccount as Wrapper;

    let mut base = vec![0xfa];
    borsh::to_writer(&mut base, &every_read()).expect("serialize");

    for at in 0..base.len() {
        let mut input = base.clone();

        for value in 0..=u8::MAX {
            input[at] = value;

            layout_parity::compare(
                Wrapper::try_unpack,
                Wrapper::__try_unpack_borsh,
                Wrapper::__try_unpack_layout,
                &input,
            );
        }
    }
}

#[test]
fn variable_accounts_keep_borsh_only() {
    let names: Vec<_> = fixed_layout::FixedLayoutAccount::__LAYOUT_ACCOUNTS
        .iter()
        .map(|(name, ..)| *name)
        .collect();

    assert_eq!(names, ["EveryRead"]);
}

#[test]
fn other_fixed_accounts_match_borsh() {
    check_layout_parity!(dca::DcaAccount);
    check_layout_parity!(invite_escrow::InviteEscrowAccount);
    check_layout_parity!(limit_order2::LimitOrder2Account);
    check_layout_parity!(truncation_guards::TruncationGuardsAccount);
}

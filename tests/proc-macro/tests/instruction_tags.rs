//!
//! Instructions with more than one discriminator, and accounts that are left out of the list.
//!

use shipstern_core::{instruction::Path, ParseError, Pubkey};
use shipstern_proc_macro::include_shipstern_parser;
use shipstern_test_utils::p;

include_shipstern_parser!("../idls/instruction_tags.json");

use instruction_tags::instruction::Instruction as Ix;

fn parse(data: &[u8], accounts: &[Pubkey]) -> Result<Ix, ParseError> {
    instruction_tags::resolve_instruction_default(accounts, data, &Path::new_single(0))
        .map(|parsed| parsed.instruction)
}

fn keys(count: u8) -> Vec<Pubkey> { (1..=count).map(|byte| Pubkey::new([byte; 32])).collect() }

fn key(byte: u8) -> Pubkey { Pubkey::new([byte; 32]) }

/// `Short` is declared before `Long`, and `Long` declares its second tag first.
#[test]
fn the_instruction_with_more_tags_is_tried_first() {
    let Ok(Ix::Long { args, .. }) = parse(&[26, 1, 5, 0], &[]) else {
        panic!("expected Long");
    };

    // Neither tag is a field.
    let instruction_tags::instruction::LongArgs { amount } = args;

    assert_eq!(amount, 5);

    // 0x0509 is data of `Short`, not a second tag.
    let Ok(Ix::Short { args, .. }) = parse(&[26, 9, 5], &[]) else {
        panic!("expected Short");
    };

    assert_eq!(args.amount, 0x0509);
}

#[test]
fn equal_tags_in_another_order_are_split_by_account_count() {
    assert!(matches!(
        parse(&[26, 2], &keys(4)),
        Ok(Ix::PairOfFour { .. })
    ));
    assert!(matches!(
        parse(&[26, 2], &keys(2)),
        Ok(Ix::PairOfTwo { .. })
    ));

    // `Short` could read these bytes too, but they are tagged as the pair.
    assert!(matches!(
        parse(&[26, 2, 5], &keys(1)),
        Err(ParseError::DiscriminatorNotFound(_))
    ));
}

#[test]
fn args_start_after_the_omitted_tags() {
    // The second tag is a kept field, so it is read with the args.
    let Ok(Ix::KeptKind { args, .. }) = parse(&[30, 4, 5, 0], &[]) else {
        panic!("expected KeptKind");
    };

    assert_eq!((args.kind, args.amount), (4, 5));

    let Ok(Ix::Gap { args, .. }) = parse(&[40, 1, 7, 5, 0], &[]) else {
        panic!("expected Gap");
    };

    assert_eq!(args.amount, 5);
}

#[test]
fn a_size_splits_equal_tags() {
    assert!(matches!(parse(&[1, 2, 5, 0], &[]), Ok(Ix::Wide { .. })));
    assert!(matches!(
        parse(&[1, 2, 5, 0, 6, 0], &[]),
        Ok(Ix::WideLonger { .. })
    ));
    assert!(parse(&[1, 2, 5, 0, 6], &[]).is_err());
}

/// Behind a size, the constant's bytes are still in the struct.
#[test]
fn a_kept_tag_behind_a_size_is_read() {
    let Ok(Ix::SizeFirst { args, .. }) = parse(&[64, 5, 0], &[]) else {
        panic!("expected SizeFirst");
    };

    assert_eq!((args.tag, args.amount), (64, 5));
}

/// Any count can hold signers, and Token-2022 never takes the sysvar with all three records.
#[test]
fn declared_signers_leave_only_the_required_count() {
    let Ok(Ix::ConfidentialTransfer { accounts, .. }) = parse(&[27, 7], &keys(4)) else {
        panic!("expected ConfidentialTransfer");
    };

    assert_eq!(accounts.equality_record, None);
    assert_eq!(
        (accounts.destination_token, accounts.authority),
        (key(3), key(4))
    );

    for count in [3, 5, 7, 8, 13] {
        let error = parse(&[27, 7], &keys(count)).expect_err("undecidable");

        assert!(
            error.to_string().contains("`confidentialTransfer`"),
            "{count}: {error}"
        );
    }
}

#[test]
fn the_count_decides_without_declared_signers() {
    let Ok(Ix::OneOptional { accounts, .. }) = parse(&[60], &keys(2)) else {
        panic!("expected OneOptional");
    };

    assert_eq!((accounts.a, accounts.b, accounts.c), (key(1), None, key(2)));

    let Ok(Ix::OneOptional { accounts, .. }) = parse(&[60], &keys(3)) else {
        panic!("expected OneOptional");
    };

    assert_eq!(
        (accounts.a, accounts.b, accounts.c),
        (key(1), Some(key(2)), key(3))
    );
    assert!(parse(&[60], &keys(4)).is_err());

    // One of two is present, and nothing tells which.
    assert!(parse(&[61], &keys(3)).is_err());

    let Ok(Ix::TwoOptional { accounts, .. }) = parse(&[61], &keys(4)) else {
        panic!("expected TwoOptional");
    };

    assert_eq!((accounts.c, accounts.d), (Some(key(3)), key(4)));
}

#[test]
fn a_fixed_account_must_hold_its_address() {
    let clock = p("SysvarC1ock11111111111111111111111111111111");

    let Ok(Ix::FixedAfterOptional { accounts, .. }) = parse(&[63], &[key(1), clock]) else {
        panic!("expected FixedAfterOptional");
    };

    assert_eq!((accounts.b, accounts.clock), (None, clock));

    // Here `b` is present and the clock is left off.
    let error = parse(&[63], &keys(2)).expect_err("undecidable");

    assert!(
        error.to_string().contains("`fixedAfterOptional`"),
        "{error}"
    );
}

#[test]
fn optional_accounts_at_the_end_are_filled_in_order() {
    let Ok(Ix::LastOptional { accounts, .. }) = parse(&[62], &keys(2)) else {
        panic!("expected LastOptional");
    };

    assert_eq!((accounts.b, accounts.c), (Some(key(2)), None));
}

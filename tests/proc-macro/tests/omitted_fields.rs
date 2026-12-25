//!
//! `defaultValueStrategy: omitted` hides a field from the generated inputs, but its default is
//! still on the wire. Only the bytes that the parser strips as the discriminator are left out of
//! the struct.
//!

use borsh::BorshDeserialize;
use shipstern_proc_macro::include_shipstern_parser;
use shipstern_test_utils::p;

include_shipstern_parser!("../idls/omitted_fields.json");
include_shipstern_parser!("../idls/external_signature.json");

use omitted_fields::{
    account::Account, instruction::Instruction, FixedOption, OmittedFieldsAccount, Payload,
};

/// The omitted `version` and then `amount`.
const BODY: [u8; 9] = [1, 8, 7, 6, 5, 4, 3, 2, 1];
const AMOUNT: u64 = 0x0102_0304_0506_0708;

#[test]
fn accounts_read_the_version_after_the_discriminator() {
    for prefix in [
        &[0xb1][..],
        &[0xb2],
        &[0xb3],
        &[0xb4],
        &[0xb5],
        &[9, 0xb6],
        &[0x55],
        &[],
    ] {
        let data = [prefix, &BODY].concat();
        let parsed = OmittedFieldsAccount::try_unpack(&data).expect("decodes");

        let (version, amount) = match parsed.account {
            Account::FieldKey(a) => (a.version, a.amount),
            Account::LaterKey(a) => (a.version, a.amount),
            Account::Constant(a) => (a.version, a.amount),
            Account::ConstantWithoutField(a) => (a.version, a.amount),
            Account::BareConstant(a) => (a.version, a.amount),
            Account::OffsetConstant(a) => (a.version, a.amount),
            Account::ShortConstant(a) => (a.version, a.amount),
            Account::Size(a) => (a.version, a.amount),
        };

        assert_eq!((version, amount), (1, AMOUNT), "prefix {prefix:02x?}");
    }
}

/// The constant is a `u32`, so its field is dropped only when all 4 bytes count as stripped.
#[test]
fn instruction_reads_the_version_after_a_wide_constant() {
    let path = shipstern_core::instruction::Path::new_single(0);
    let data = [&[7, 0, 0, 0][..], &BODY].concat();

    let parsed = omitted_fields::resolve_instruction_default(&[], &data, &path).expect("parses");
    let Instruction::Touch { args, .. } = parsed.instruction;

    assert_eq!((args.version, args.amount), (1, AMOUNT));
}

#[test]
fn defined_types_read_their_omitted_fields() {
    let payload = Payload::try_from_slice(&[1, 0xaa, 0xbb, 5, 0]).expect("decodes");

    assert_eq!((payload.salt, payload.value), (vec![0xaa, 0xbb], 5));

    // The `None` padding covers the omitted byte too.
    let option = FixedOption::try_from_slice(&[0, 0, 0, 0, 0xee]).expect("decodes");

    assert_eq!((option.value, option.tail), (None, 0xee));
}

/// Mainnet account 1FokMcnN1QABpjQAbJBEFbZ3A6kh1QqgvhbD8E8KRzS. Its number constant is the first
/// omitted field, so the struct starts at `scheme`.
#[test]
fn an_external_signature_account_is_read_after_its_tag() {
    let data = hex::decode(concat!(
        "0100000016706173736b65792e616c7469747564652e6275696c6400000000000000000000bd",
        "186d71aa5a35d42a2a11071880813b168999434753578170d47d8c59ea5719d58b87131bba8e",
        "91e50221f50e0e41505f8582777fb4f53dd8108c94e9f23dcf0300007e4f02d4e89745defff5",
        "10f0c8ab6585f148fa01a71f25c40c8a1ad568cd501408070000000000000200000000000000",
    ))
    .expect("hex");

    let parsed = external_signature_program::ExternalSignatureProgramAccount::try_unpack(&data)
        .expect("decodes");
    let external_signature_program::account::Account::P256WebauthnAccount(account) = parsed.account;

    assert_eq!((account.scheme, account.rp_id_len), (0, 22));
    assert!(account.rp_id.starts_with(b"passkey.altitude.build\0"));
    assert_eq!(
        account.session_key_public_key,
        p("9W4FNGSQyRufpuy2SLKKq5qiTheTgc4Y9Q1SEuzsLGk3")
    );
    assert_eq!((account.session_key_expiration, account.counter), (1800, 2));
}

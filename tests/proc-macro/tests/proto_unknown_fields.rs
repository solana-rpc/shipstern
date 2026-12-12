use prost::{
    encoding::{DecodeContext, WireType},
    Message,
};
use shipstern_core::instruction::Path;
use shipstern_proc_macro::include_shipstern_parser;

include_shipstern_parser!("../idls/map_and_set.json");
include_shipstern_parser!("../idls/constant_bytes_account.json");
include_shipstern_parser!("../idls/big_endian_enum_tag.json");

// Fields 1000 (varint) and 1001 (length-delimited), as a newer schema might add.
const UNKNOWN_VARINT: [u8; 3] = [0xc0, 0x3e, 0x01];
const UNKNOWN_BYTES: [u8; 5] = [0xca, 0x3e, 0x02, 0xaa, 0xbb];

#[test]
fn instructions_skip_unknown_fields() {
    let instruction = |tail: u64| {
        // `put`: discriminator 1, empty `scores` map, empty `tags` set, then `tail`.
        let mut wire = vec![1];
        wire.extend(0_u32.to_le_bytes());
        wire.extend(0_u32.to_le_bytes());
        wire.extend(tail.to_le_bytes());

        map_and_set::resolve_instruction_default(&[], &wire, &Path::new_single(0)).unwrap()
    };
    let expected = instruction(42);

    // Start from another value: a skipped known tag would keep it.
    for foreign in [&UNKNOWN_VARINT[..], &UNKNOWN_BYTES[..]] {
        let mut decoded = instruction(7);
        let bytes = [expected.encode_to_vec().as_slice(), foreign].concat();

        decoded
            .merge(bytes.as_slice())
            .expect("unknown field is skipped");

        assert_eq!(decoded, expected);
    }
}

#[test]
fn instruction_oneof_merge_skips_unknown_tag() {
    // A derived oneof panics on an unknown tag; this manual one skips it.
    let mut instruction = None;
    let mut value: &[u8] = &[0x01];

    map_and_set::instruction::Instruction::merge(
        &mut instruction,
        1000,
        WireType::Varint,
        &mut value,
        DecodeContext::default(),
    )
    .expect("unknown tag is skipped");

    assert!(instruction.is_none());
    assert!(value.is_empty());
}

#[test]
fn account_wrapper_skips_unknown_fields() {
    let unpack = |data: &[u8]| {
        constant_bytes_account::ConstantBytesAccountAccount::try_unpack(data).unwrap()
    };

    let mut data = vec![1];
    data.extend_from_slice(&42_u64.to_le_bytes());
    let vault = unpack(&data);

    let mut data = vec![0; constant_bytes_account::OffsetVault::DISCRIMINATOR_OFFSET];
    data.extend_from_slice(constant_bytes_account::OffsetVault::DISCRIMINATOR);
    data.push(7);
    let offset_vault = unpack(&data);

    // Merge each account over the other: a skipped known tag keeps the old account.
    for (from, into) in [(&vault, &offset_vault), (&offset_vault, &vault)] {
        let mut decoded = into.clone();
        let bytes = [from.encode_to_vec().as_slice(), &UNKNOWN_VARINT[..]].concat();

        decoded
            .merge(bytes.as_slice())
            .expect("unknown field is skipped");

        assert_eq!(decoded, *from);
    }
}

#[test]
fn enum_wrapper_skips_unknown_fields() {
    let decoded = big_endian_enum_tag::Mode::decode(&UNKNOWN_VARINT[..]).expect("skipped");

    assert_eq!(decoded, big_endian_enum_tag::Mode::default());
}

#[test]
fn enum_wrapper_still_round_trips() {
    let idle = big_endian_enum_tag::Mode::default();
    let rate: big_endian_enum_tag::Mode = borsh::from_slice(&[0x00, 0x01, 7, 0, 0, 0]).unwrap();

    // Merge each variant over the other: a skipped known tag keeps the old variant.
    for (from, into) in [(&idle, &rate), (&rate, &idle)] {
        let mut decoded = into.clone();

        decoded.merge(from.encode_to_vec().as_slice()).unwrap();

        assert_eq!(decoded, *from);
    }
}

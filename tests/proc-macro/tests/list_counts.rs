// A list count can have any unsigned width, or be absent. The parser must read the declared one.

use borsh::BorshDeserialize;
use shipstern_proc_macro::include_shipstern_parser;

include_shipstern_parser!("../idls/list_counts.json");

use list_counts::{Call, MapAndSet, PrefixedLists, PrefixedListsNestedInner, RemainderList};

/// The bytes are written by hand from the IDL, not by the generated serializer.
#[test]
fn prefixed_counts_are_read_at_their_declared_width() {
    let wire = [
        &[2, 1, 0, 2, 0][..],      // u8 count, two u16
        &[2, 0, 0, 0, 0, 0, 0, 0], // u64 count
        &[7, 7, 7, 8, 8, 8],       // two 3-byte items
        &[1, 2, b'h', b'i'],       // shortU16 count, one string
        &[0, 1, 0, 0, 0xc0, 0x3f], // u16 BE count, 1.5f32
        &[2, 1, 9, 0],             // u8 count of u8-counted lists
        &[0xee],
    ]
    .concat();
    let value = PrefixedLists {
        numbers: vec![1, 2],
        fixed: vec![vec![7; 3], vec![8; 3]],
        strings: vec!["hi".to_owned()],
        floats: vec![1.5],
        nested: vec![
            PrefixedListsNestedInner { items: vec![9] },
            PrefixedListsNestedInner { items: vec![] },
        ],
        sentinel: 0xee,
    };

    assert_eq!(PrefixedLists::try_from_slice(&wire).unwrap(), value);
    assert_eq!(borsh::to_vec(&value).unwrap(), wire);

    for len in 0..wire.len() {
        assert!(
            PrefixedLists::try_from_slice(&wire[..len]).is_err(),
            "{len}"
        );
    }
}

#[test]
fn a_map_and_a_set_use_their_declared_count() {
    let wire = [2, 1, 10, 0, 2, 20, 0, 1, 9];
    let value = MapAndSet::try_from_slice(&wire).unwrap();
    let entries: Vec<_> = value
        .map
        .iter()
        .map(|entry| (entry.key, entry.value))
        .collect();

    assert_eq!(entries, [(1, 10), (2, 20)]);
    assert_eq!(value.set, [9]);
    assert_eq!(borsh::to_vec(&value).unwrap(), wire);
}

#[test]
fn a_u64_count_with_no_items_is_rejected() {
    let wire = [&[0][..], &u64::MAX.to_le_bytes()].concat();

    assert!(PrefixedLists::try_from_slice(&wire).is_err());
}

#[test]
fn a_list_longer_than_its_count_can_hold_is_not_written() {
    let value = PrefixedLists {
        numbers: vec![0; 256],
        ..PrefixedLists::try_from_slice(&[0; 14]).unwrap()
    };
    let error = borsh::to_vec(&value).unwrap_err();

    assert_eq!(error.kind(), borsh::io::ErrorKind::InvalidInput);
}

#[test]
fn a_remainder_list_reads_to_the_end() {
    let wire = [5, 3, 2, 10, 11, 4, 0];
    let value = RemainderList {
        kind: 5,
        calls: vec![
            Call {
                accounts: 3,
                data: vec![10, 11],
            },
            Call {
                accounts: 4,
                data: vec![],
            },
        ],
    };

    assert_eq!(RemainderList::try_from_slice(&wire).unwrap(), value);
    assert_eq!(borsh::to_vec(&value).unwrap(), wire);
    assert!(RemainderList::try_from_slice(&[5])
        .unwrap()
        .calls
        .is_empty());

    // The second item is cut after its first byte.
    assert!(RemainderList::try_from_slice(&wire[..6]).is_err());
}

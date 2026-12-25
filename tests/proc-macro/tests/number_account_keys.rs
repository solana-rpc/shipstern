//!
//! Accounts whose discriminator is a field in the struct, such as a Shank `u8` key.
//!

use shipstern_proc_macro::include_shipstern_parser;
use shipstern_test_utils::p;

include_shipstern_parser!("../idls/number_account_keys.json");

use number_account_keys::{account::Account, NumberAccountKeysAccount};

fn unpack(data: &[u8]) -> Account {
    NumberAccountKeysAccount::try_unpack(data)
        .expect("decodes")
        .account
}

#[test]
fn number_keys_select_the_account() {
    // The key is kept in the struct and is decoded with it.
    let Account::Keyed(keyed) = unpack(&[1, 2, 5, 0, 0, 0, 0, 0, 0, 0]) else {
        panic!("expected Keyed");
    };

    assert_eq!((keyed.key, keyed.amount), (513, 5));

    // `keyed` comes first in the IDL and its key is at byte 0 here, but number keys match last.
    assert!(matches!(
        unpack(&[1, 2, 5, 0, 0, 0, 0, 0, 0]),
        Account::Sized(_)
    ));
}

/// The fixed layout starts at the kept key, also when bytes follow the struct.
#[test]
fn a_kept_key_is_read_from_a_padded_account() {
    let Account::Keyed(keyed) = unpack(&[1, 2, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0]) else {
        panic!("expected Keyed");
    };

    assert_eq!((keyed.key, keyed.amount), (513, 5));
}

/// Mainnet account CC7XEhUUko1saNtEAXxo4jTSeDrDQ7ovT3NqVNihaUf of the Token ACL program.
#[test]
fn a_token_acl_mint_config_decodes() {
    let data = hex::decode(concat!(
        "01fc0101ed3ab79a5ff035b7523e5821e20cbde89e9bf990d1bf9a98b2b7a454050b6af7",
        "4afc35dd5973e1e9d70b2322055fd80948a083021e1951391f2f72bedaeae025",
        "e14b33d05ef26727249aafb92dd7b2acd45a26ecf16fc2939494311f8ff988cb",
    ))
    .expect("hex");

    let Account::MintConfig(config) = unpack(&data) else {
        panic!("expected MintConfig");
    };

    assert_eq!(config.bump, 252);
    assert!(config.enable_permissionless_thaw && config.enable_permissionless_freeze);
    assert_eq!(
        config.mint,
        p("Gy3Z9BuZAXHgtcXTyViwPu1dSvps82G3PSBaCRbFSRgz")
    );
    assert_eq!(
        config.gating_program,
        p("GATEzzqxhJnsWF6vHRsgtixxSB8PaQdcqGEVTEHWiULz")
    );
}

/// The parser reads these fields with another width than the IDL gives them.
#[test]
fn a_number_keyed_account_with_a_misread_field_is_unknown() {
    let unsized_bytes = &[2, 1, 0, 0, 0, 0][..];
    let wide_bool = &[4, 1, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0];
    let sized_struct = &[5, 8, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0];

    for data in [unsized_bytes, wide_bool, sized_struct] {
        let error = NumberAccountKeysAccount::try_unpack(data).expect_err("no match");

        assert!(error.to_string().contains("Unknown account"), "{error}");
    }
}

/// The kept `bump` is before the omitted key, so the struct starts at `bump`.
#[test]
fn an_omitted_key_after_a_kept_field_is_decoded_with_it() {
    let Account::KeyAfterBump(account) = unpack(&[9, 3, 5, 0, 0, 0, 0, 0, 0, 0]) else {
        panic!("expected KeyAfterBump");
    };

    assert_eq!((account.bump, account.amount), (9, 5));
}

#[test]
fn bytes_discriminator_kept_in_the_struct_is_decoded_with_it() {
    // The omitted `bump` before it is in the struct too.
    let Account::KeptBytes(account) = unpack(&[9, 0xb7, 5, 0, 0, 0, 0, 0, 0, 0]) else {
        panic!("expected KeptBytes");
    };

    assert_eq!(
        (account.bump, account.tag, account.amount),
        (9, vec![0xb7], 5)
    );
}

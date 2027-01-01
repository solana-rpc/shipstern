//!
//! Which omitted fields an event struct reads: those after the last constant behind a CPI
//! envelope, and those after the first discriminator without one.
//!

use base64::Engine;
use shipstern_core::Pubkey;
use shipstern_proc_macro::include_shipstern_parser;

include_shipstern_parser!("../idls/omitted_event_fields.json");

use omitted_event_fields::event::Event;

fn resolve(data: &[u8]) -> Event {
    let program = Pubkey::new(omitted_event_fields::PROGRAM_ID);
    let encoded = base64::engine::general_purpose::STANDARD.encode(data);

    let mut events = omitted_event_fields::resolve_events_from_logs(&[
        format!("Program {program} invoke [1]"),
        format!("Program data: {encoded}"),
        format!("Program {program} success"),
    ]);

    assert_eq!(events.len(), 1);

    events.remove(0).event
}

#[test]
fn events_read_only_the_omitted_fields_after_the_prefix() {
    let amount = 5_u64.to_le_bytes();

    let logged = [
        &[0xb1, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 1][..],
        &amount,
    ]
    .concat();
    let Event::Logged { args, .. } = resolve(&logged) else {
        panic!("expected Logged");
    };

    assert_eq!((args.version, args.amount), (1, 5));

    // `PayloadOnly` has neither constant in its struct; `Reversed` declares the last one first.
    for discriminator in [
        [0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8],
        [0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8],
        [0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8],
    ] {
        let enveloped = [&discriminator[..], &[1], &amount].concat();

        let (version, amount) = match resolve(&enveloped) {
            Event::Enveloped { args, .. } => (args.version, args.amount),
            Event::PayloadOnly { args, .. } => (args.version, args.amount),
            Event::Reversed { args, .. } => (args.version, args.amount),
            other => panic!("unexpected {other:?}"),
        };

        assert_eq!((version, amount), (1, 5), "{discriminator:02x?}");
    }
}

/// The nested event has no constants in the data, but its omitted `version` is there.
#[test]
fn a_nested_event_reads_its_omitted_version() {
    let data = [
        &[0xd1, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 1][..],
        &5_u64.to_le_bytes(),
        &[0xee],
    ]
    .concat();
    let Event::Outer { args, .. } = resolve(&data) else {
        panic!("expected Outer");
    };

    assert_eq!(
        (args.inner.version, args.inner.amount, args.tail),
        (1, 5, 0xee)
    );
}

/// The kept `bump` is before the omitted discriminator, so the args start at `bump`.
#[test]
fn a_kept_field_before_the_discriminator_is_read() {
    let data = [&[9, 1, 2, 3, 4, 5, 6, 7, 8][..], &5_u64.to_le_bytes()].concat();

    let Event::KeyAfterBump { args, .. } = resolve(&data) else {
        panic!("expected KeyAfterBump");
    };

    assert_eq!((args.bump, args.amount), (9, 5));
}

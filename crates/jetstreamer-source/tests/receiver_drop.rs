mod common;

use std::{
    collections::HashMap,
    sync::{atomic::AtomicUsize, Arc},
};

use common::{config, failing_archive, first_request, setup, WINDOW};
use shipstern::sources::{FromConfig, SourceContext, SourceExitStatus, SourceTrait};
use shipstern_core::Filters;
use shipstern_jetstream_source::JetstreamSource;
use tokio::sync::{broadcast, mpsc};

#[test]
fn a_dropped_receiver_exits_with_receiver_dropped_after_the_caller_signal() {
    let requests = Arc::new(AtomicUsize::new(0));
    let archive = failing_archive(Arc::clone(&requests));
    let (caller_tx, _) = broadcast::channel(1);
    let config = config(&archive, Some(caller_tx.clone()));

    // SAFETY: no other test runs in this process, and the archive thread and libtest's main
    // thread do not touch the environment.
    let rt = unsafe { setup(&config, &archive) };

    rt.block_on(async {
        // No update arrives, so no send fails. Only the closed channel tells
        // connect that the receiver is gone.
        let (tx, rx) = mpsc::channel(1);
        drop(rx);

        let source = JetstreamSource::from_config(config);
        let connect = source.connect(SourceContext::new(Filters::new(HashMap::new()), tx));
        tokio::pin!(connect);

        tokio::select! {
            res = &mut connect => panic!("connect ended first: {res:?}"),
            () = first_request(&requests) => {},
        }

        let _ = caller_tx.send(());
        let res = tokio::time::timeout(WINDOW, &mut connect).await;

        assert!(
            matches!(res, Ok(Ok(SourceExitStatus::ReceiverDropped))),
            "a dropped receiver did not end as ReceiverDropped: {res:?}"
        );
    });
}

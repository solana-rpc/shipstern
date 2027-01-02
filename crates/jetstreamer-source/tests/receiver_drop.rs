mod common;

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use common::{config, failing_archive, first_request, setup, WINDOW};
use shipstern::sources::{FromConfig, SourceContext, SourceExitStatus, SourceTrait};
use shipstern_core::Filters;
use shipstern_jetstream_source::JetstreamSource;
use tokio::sync::mpsc;

#[test]
fn dropping_the_receiver_stops_the_firehose_while_downloads_fail() {
    let requests = Arc::new(AtomicUsize::new(0));
    let archive = failing_archive(Arc::clone(&requests));
    let config = config(&archive, None);

    // SAFETY: no other test runs in this process, and the archive thread and libtest's main
    // thread do not touch the environment.
    let rt = unsafe { setup(&config) };

    rt.block_on(async {
        let source = JetstreamSource::from_config(config);

        // An already-dropped receiver exits immediately without starting the firehose.
        let (closed_tx, closed_rx) = mpsc::channel(1);
        drop(closed_rx);
        let early = source
            .connect(SourceContext::new(Filters::new(HashMap::new()), closed_tx))
            .await;
        assert!(
            matches!(early, Ok(SourceExitStatus::ReceiverDropped)),
            "an already-dropped receiver did not exit immediately: {early:?}"
        );
        assert_eq!(
            requests.load(Ordering::SeqCst),
            0,
            "an already-dropped receiver must not issue archive requests"
        );

        // Dropping the receiver while downloads are failing (no update arrives and no
        // caller shutdown signal is sent) still stops the firehose and exits as
        // ReceiverDropped.
        let (tx, rx) = mpsc::channel(1);
        let connect = source.connect(SourceContext::new(Filters::new(HashMap::new()), tx));
        tokio::pin!(connect);

        tokio::select! {
            res = &mut connect => panic!("connect ended first: {res:?}"),
            () = first_request(&requests) => {},
        }

        drop(rx);

        let res = tokio::time::timeout(WINDOW, &mut connect).await;
        assert!(
            matches!(res, Ok(Ok(SourceExitStatus::ReceiverDropped))),
            "a dropped receiver did not end as ReceiverDropped: {res:?}"
        );

        // Give any in-flight attempt a moment to finish, then confirm no retries follow.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let at_stop = requests.load(Ordering::SeqCst);
        tokio::time::sleep(WINDOW).await;
        assert_eq!(
            requests.load(Ordering::SeqCst),
            at_stop,
            "the firehose kept downloading after the receiver dropped"
        );
    });
}

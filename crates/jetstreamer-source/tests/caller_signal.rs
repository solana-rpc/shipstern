mod common;

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use common::{config, failing_archive, first_request, runtime, setup, WINDOW};
use tokio::sync::broadcast;

#[test]
fn a_caller_signal_stops_the_firehose_while_downloads_fail() {
    let requests = Arc::new(AtomicUsize::new(0));
    let archive = failing_archive(Arc::clone(&requests));
    let (caller_tx, _) = broadcast::channel(1);
    let config = config(&archive, Some(caller_tx.clone()));

    // SAFETY: no other test runs in this process, and the archive thread and libtest's main
    // thread do not touch the environment.
    let rt = unsafe { setup(&config, &archive) };

    rt.block_on(async {
        let run = runtime(config).try_run_async();
        tokio::pin!(run);

        tokio::select! {
            res = &mut run => panic!("the runtime ended first: {res:?}"),
            () = first_request(&requests) => {},
        }

        // Stop through the caller's sender only. The runtime keeps running.
        let _ = caller_tx.send(());

        // Let the failed attempt end, then a retry is the only new request.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let at_stop = requests.load(Ordering::SeqCst);
        let res = tokio::time::timeout(WINDOW, &mut run).await;

        assert_eq!(
            requests.load(Ordering::SeqCst),
            at_stop,
            "the firehose kept downloading after the caller's signal"
        );
        assert!(
            matches!(res, Ok(Ok(()))),
            "the caller's signal did not end the run: {res:?}"
        );
    });
}

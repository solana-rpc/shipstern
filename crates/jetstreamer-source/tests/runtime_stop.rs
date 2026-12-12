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
fn dropping_the_runtime_stops_the_firehose_while_downloads_fail() {
    let requests = Arc::new(AtomicUsize::new(0));
    let archive = failing_archive(Arc::clone(&requests));
    let (caller_tx, _) = broadcast::channel(1);
    let config = config(&archive, Some(caller_tx.clone()));

    // SAFETY: no other test runs in this process, and the archive thread and libtest's main
    // thread do not touch the environment.
    let rt = unsafe { setup(&config, &archive) };

    rt.block_on(async {
        let runtime = runtime(config);

        // Dropping the runtime future aborts the source task, as a stop does.
        tokio::select! {
            res = runtime.try_run_async() => panic!("the runtime ended first: {res:?}"),
            () = first_request(&requests) => {},
        }

        // Let the failed attempt end, then a retry is the only new request.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let at_stop = requests.load(Ordering::SeqCst);
        tokio::time::sleep(WINDOW).await;

        assert_eq!(
            requests.load(Ordering::SeqCst),
            at_stop,
            "the detached firehose workers kept downloading after the runtime stopped"
        );
        assert_eq!(
            caller_tx.receiver_count(),
            0,
            "the forwarder still holds a receiver on the caller channel"
        );
    });
}

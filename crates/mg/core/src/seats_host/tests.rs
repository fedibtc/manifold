use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use fedimint_server::config::driven::write_frame;
use tokio::sync::{mpsc, oneshot};

use super::{FromHost, SeatOutcome, SeatRoute, SeatRun, read_host};

/// One seat restarted while its sibling keeps running: the first run's late
/// exit acknowledgement, and a duplicate of it, reach neither the seat's new
/// run nor the sibling. Only each run's own acknowledgement ends it.
#[tokio::test]
async fn an_earlier_runs_exit_never_ends_a_later_run() {
    let (old_run, new_run, sibling) = (SeatRun(0), SeatRun(2), SeatRun(1));
    let seats = Arc::new(StdMutex::new(HashMap::new()));
    let mut exits = HashMap::new();
    for run in [new_run, sibling] {
        let (control, _) = mpsc::unbounded_channel();
        let (exit, exited) = oneshot::channel();
        seats
            .lock()
            .unwrap()
            .insert(run, SeatRoute { control, exit });
        exits.insert(run, exited);
    }
    let (daemon_end, mut host_end) = tokio::net::UnixStream::pair().unwrap();
    let (read, _write) = daemon_end.into_split();
    let reader = tokio::spawn(read_host(read, seats.clone(), std::sync::Weak::new(), 0));

    for _ in 0..2 {
        write_frame(
            &mut host_end,
            &FromHost::Exited {
                run: old_run,
                outcome: SeatOutcome::Stopped,
            },
        )
        .await
        .unwrap();
    }
    write_frame(
        &mut host_end,
        &FromHost::Exited {
            run: new_run,
            outcome: SeatOutcome::Failed,
        },
    )
    .await
    .unwrap();

    let new_exit = exits.remove(&new_run).unwrap();
    assert_eq!(new_exit.await.unwrap(), SeatOutcome::Failed);
    let mut sibling_exit = exits.remove(&sibling).unwrap();
    assert!(matches!(
        sibling_exit.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(seats.lock().unwrap().contains_key(&sibling));
    reader.abort();
}

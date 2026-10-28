use std::time::Duration;

use super::*;
use crate::tui::command::Cancellation;
use crate::tui::command::Request;
use crate::tui::command::Runner;

fn graph(start: usize, count: usize) -> String {
    (start..start + count)
        .map(|index| {
            format!(
                "\x1b[35m○  _PREFIX:c{index}_PREFIX:k{index} \x1b[1m界é🙂\x1b[0m\n│  revision \
                 {index}\n~\n"
            )
        })
        .collect()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn chunk_boundaries_preserve_rows_unicode_and_ansi_with_reference_batch_sizes() {
    runtime().block_on(async {
        let text = graph(0, 70);
        let expected = super::super::parse_log(text.as_bytes()).unwrap();
        for size in [1, 2, 7, 8192] {
            let (send, receive) = mpsc::channel(2);
            let text = text.clone();
            let producer = tokio::spawn(async move {
                for chunk in text.as_bytes().chunks(size) {
                    send.send(chunk.to_vec()).await.unwrap();
                }
            });
            let (control, requests) = mpsc::channel(1);
            control.send(()).await.unwrap();
            let mut batches = Vec::new();
            let final_batch = parse(receive, requests, 50, &mut |batch| {
                batches.push(batch);
                control.try_send(()).unwrap();
            })
            .await
            .unwrap();
            batches.push(final_batch);
            producer.await.unwrap();
            assert_eq!(
                batches
                    .iter()
                    .map(|batch| (batch.rows.len(), batch.has_more))
                    .collect::<Vec<_>>(),
                [(51, true), (19, false)]
            );
            assert_eq!(
                batches
                    .into_iter()
                    .flat_map(|batch| batch.rows)
                    .collect::<Vec<_>>(),
                expected
            );
        }
    });
}

#[cfg(unix)]
fn runner(directory: &std::path::Path) -> Runner {
    Runner {
        executable: "/bin/sh".into(),
        workspace: directory.to_owned(),
        global_args: vec!["-c".into()],
        environment: Vec::new(),
        cancellation: Cancellation::default(),
        askpass: None,
    }
}

#[test]
#[cfg(unix)]
fn streams_before_process_exit_and_requests_more_without_restarting() {
    let runtime = runtime();
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("first"), graph(0, 5)).unwrap();
    std::fs::write(directory.path().join("last"), graph(5, 2)).unwrap();
    let runner = runner(directory.path());
    let prepared = runner.prepare(Request::new(
        "printf x >> starts; printf initial-warning >&2; sleep 0.1; cat first; while [ ! -f \
         proceed ]; do sleep 0.01; done; cat last; printf late-warning >&2",
        [] as [&str; 0],
    ));
    let (control, requests) = mpsc::channel(1);
    control.try_send(()).unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let (warnings, warning) = std::sync::mpsc::channel();
    let worker = runtime.spawn(run(
        prepared,
        requests,
        1,
        move |batch| {
            send.send(batch).unwrap();
        },
        move |text| {
            warnings.send(text).unwrap();
        },
    ));
    assert_eq!(
        warning.recv_timeout(Duration::from_secs(5)).unwrap(),
        "initial-warning"
    );
    let first = receive.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(first.rows.len(), 2);
    assert!(first.has_more);
    assert!(!worker.is_finished());
    assert!(receive.try_recv().is_err());
    std::fs::write(directory.path().join("proceed"), "").unwrap();
    let mut rows = first.rows;
    loop {
        control.try_send(()).unwrap();
        let batch = receive.recv_timeout(Duration::from_secs(5)).unwrap();
        rows.extend(batch.rows);
        if !batch.has_more {
            break;
        }
    }
    let result = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap()
    });
    assert_eq!(result, Ok(String::new()));
    assert!(warning.try_recv().is_err());
    assert_eq!(
        std::fs::read(directory.path().join("starts")).unwrap(),
        b"x"
    );
    assert_eq!(rows.len(), 7);
    assert_eq!(rows.last().unwrap().commit_id, "k6");
}

#[test]
#[cfg(unix)]
fn cancelling_a_paused_stream_reaps_the_child_and_preserves_failure_diagnostics() {
    let runtime = runtime();
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("graph"), graph(0, 70)).unwrap();
    let runner = runner(directory.path());
    let prepared = runner.prepare(Request::new(
        "echo $$ > pid; cat graph; sleep 30",
        [] as [&str; 0],
    ));
    let (control, requests) = mpsc::channel(1);
    control.try_send(()).unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let worker = runtime.spawn(run(
        prepared,
        requests,
        1,
        move |batch| {
            send.send(batch).unwrap();
        },
        |_| {},
    ));
    receive.recv_timeout(Duration::from_secs(5)).unwrap();
    let pid: i32 = std::fs::read_to_string(directory.path().join("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    drop(control);
    runner.cancellation.close();
    let result = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap()
    });
    assert!(result.is_err());
    assert!(nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err());

    let runner = self::runner(directory.path());
    let prepared = runner.prepare(Request::new(
        "printf invalid-revset >&2; exit 1",
        [] as [&str; 0],
    ));
    let (control, requests) = mpsc::channel(1);
    control.try_send(()).unwrap();
    let result = runtime.block_on(run(
        prepared,
        requests,
        50,
        |_| panic!("failed command must not replace rows"),
        |_| panic!("failed command must return its diagnostics"),
    ));
    assert_eq!(result, Err("invalid-revset".into()));
}

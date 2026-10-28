use super::*;
use crate::tui::command::Cancellation;
use crate::tui::command::Request;
use crate::tui::command::Runner;

struct Fixture {
    runtime: tokio::runtime::Runtime,
    server: Server,
    events: mpsc::Receiver<Event>,
}

impl Fixture {
    fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (server, events) =
            Server::initialize(&runtime, std::env::current_exe().unwrap()).unwrap();
        Self {
            runtime,
            server,
            events,
        }
    }

    fn request(&self, grant: &Grant, prompt: &str) -> JoinHandle<io::Result<Vec<u8>>> {
        let address = grant.shared.socket.clone();
        let key = grant.key.clone();
        let prompt = prompt.to_owned();
        self.runtime
            .spawn_blocking(move || request_password(&address, &key, &prompt))
    }

    fn open(&self) -> Prompt {
        match self.events.recv_timeout(Duration::from_secs(5)).unwrap() {
            Event::Open(prompt) => prompt,
            Event::Close(_) => panic!("unexpected close"),
        }
    }

    fn closed(&self, id: u64) {
        let event = self.events.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(event, Event::Close(closed) if closed == id));
    }

    fn result(&self, request: JoinHandle<io::Result<Vec<u8>>>) -> io::Result<Vec<u8>> {
        self.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), request)
                .await
                .unwrap()
                .unwrap()
        })
    }
}

#[test]
fn authenticated_request_returns_secret_empty_and_username_answers() {
    let fixture = Fixture::new();
    let grant = fixture.server.client().register();
    grant.started(std::process::id());
    for (prompt, secret, answer) in [
        ("Password:", true, "test-secret"),
        ("Passphrase:", true, ""),
        ("Username:", false, "test-user"),
    ] {
        let request = fixture.request(&grant, prompt);
        let prompt = fixture.open();
        assert_eq!(prompt.secret, secret);
        prompt.response.send(Some(answer.to_owned())).unwrap();
        assert_eq!(fixture.result(request).unwrap(), answer.as_bytes());
        fixture.closed(prompt.id);
    }
}

#[test]
fn cancellation_and_command_exit_close_the_matching_prompt() {
    let fixture = Fixture::new();
    let grant = fixture.server.client().register();
    grant.started(std::process::id());
    let request = fixture.request(&grant, "Password:");
    let prompt = fixture.open();
    prompt.response.send(None).unwrap();
    assert!(fixture.result(request).is_err());
    fixture.closed(prompt.id);

    let request = fixture.request(&grant, "Password:");
    let prompt = fixture.open();
    drop(grant);
    assert!(fixture.result(request).is_err());
    fixture.closed(prompt.id);
    assert!(prompt.response.send(Some("too-late".into())).is_err());
}

#[test]
fn unknown_keys_and_unrelated_processes_never_open_a_prompt() {
    let fixture = Fixture::new();
    let grant = fixture.server.client().register();
    grant.started(u32::MAX);
    assert!(
        fixture
            .result(fixture.request(&grant, "Password:"))
            .is_err()
    );
    grant.started(std::process::id());
    let address = grant.shared.socket.clone();
    let request = fixture
        .runtime
        .spawn_blocking(move || request_password(&address, "wrong-key", "Password:"));
    assert!(fixture.result(request).is_err());
    assert!(fixture.events.try_recv().is_err());
}

#[test]
fn disconnect_dismisses_prompt_and_server_drop_removes_private_files() {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::new();
    let grant = fixture.server.client().register();
    grant.started(std::process::id());
    let socket = grant.shared.socket.clone();
    assert_eq!(
        std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let mut connection = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    writeln!(connection, "{}\nPassword:", grant.key).unwrap();
    let prompt = fixture.open();
    drop(connection);
    fixture.closed(prompt.id);
    assert!(prompt.response.send(Some("too-late".into())).is_err());
    let helper = grant.shared.executable.clone();
    assert_eq!(
        std::fs::read_link(&helper).unwrap(),
        std::env::current_exe().unwrap()
    );
    drop(fixture.server);
    assert!(!socket.exists());
    assert!(!helper.exists());
}

// Invoked as a real child of Runner to exercise per-command grants and peer PIDs.
#[test]
fn helper_child() {
    let Some(address) = std::env::var_os("KKUI_TEST_ASKPASS_CHILD") else {
        return;
    };
    assert_eq!(address, std::env::var_os("KKUI_ASKPASS_ADDR").unwrap());
    let key = std::env::var("KKUI_ASKPASS_KEY").unwrap();
    let answer = request_password(Path::new(&address), &key, "Username:").unwrap();
    assert_eq!(answer, b"child-user");
}

#[test]
fn only_recorded_commands_receive_helper_environment_and_exit_revokes_the_grant() {
    let fixture = Fixture::new();
    let client = fixture.server.client();
    let runner = Runner {
        executable: std::env::current_exe().unwrap(),
        workspace: std::env::current_dir().unwrap(),
        global_args: vec!["--exact".into()],
        environment: vec![(
            "KKUI_TEST_ASKPASS_CHILD".into(),
            client.0.socket.as_os_str().to_owned(),
        )],
        cancellation: Cancellation::default(),
        askpass: Some(client.clone()),
    };
    let request = Request::new("tui::askpass::unix::tests::helper_child", ["--nocapture"]);
    let prepared = runner.prepare_feedback(request.clone());
    let child = fixture.runtime.spawn(prepared.execute());
    let prompt = fixture.open();
    assert!(!prompt.secret);
    prompt.response.send(Some("child-user".into())).unwrap();
    fixture.closed(prompt.id);
    let output = fixture.runtime.block_on(child).unwrap().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(client.0.registrations.lock().unwrap().is_empty());

    // A read runs without a grant, so the helper test rejects its missing key.
    let output = fixture
        .runtime
        .block_on(runner.prepare(request).execute())
        .unwrap();
    assert!(!output.status.success());
    assert!(fixture.events.try_recv().is_err());
}

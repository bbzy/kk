use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
#[cfg(not(unix))]
use std::sync::mpsc;

use tokio::sync::oneshot;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::Client;
#[cfg(unix)]
pub use unix::Server;
#[cfg(all(unix, test))]
pub(super) use unix::request_password;

pub struct Prompt {
    pub id: u64,
    pub text: String,
    pub secret: bool,
    pub response: oneshot::Sender<Option<String>>,
}

pub enum Event {
    Open(Prompt),
    Close(u64),
}

// This is a private same-executable entry point, before ordinary CLI parsing.
// The public command surface does not gain an askpass command or option.
pub fn subprocess() -> Result<bool, String> {
    let address = std::env::var_os("KKUI_ASKPASS_ADDR").filter(|value| !value.is_empty());
    let (address, key) = if let Some(address) = address {
        (Some(address), std::env::var_os("KKUI_ASKPASS_KEY"))
    } else {
        (
            std::env::var_os("KKUI_SSH_ASKPASS_ADDR").filter(|value| !value.is_empty()),
            std::env::var_os("KKUI_SSH_ASKPASS_KEY"),
        )
    };
    let Some(address) = address else {
        return Ok(false);
    };
    // Backend commands inherit these variables too. Only the private helper
    // symlink enters this protocol; an ordinary kk command must still run.
    let address = PathBuf::from(address);
    if std::env::args_os().next().map(PathBuf::from) != Some(address.with_file_name("askpass")) {
        return Ok(false);
    }
    let prompt = std::env::args_os().nth(1).unwrap_or_default();
    run_helper(address, key.unwrap_or_default(), prompt).map_err(|error| error.to_string())?;
    Ok(true)
}

#[cfg(unix)]
fn run_helper(address: PathBuf, key: OsString, prompt: OsString) -> io::Result<()> {
    use std::io::Write as _;
    let password =
        unix::request_password(&address, &key.to_string_lossy(), &prompt.to_string_lossy())?;
    io::stdout().lock().write_all(&password)
}

#[cfg(not(unix))]
fn run_helper(_: PathBuf, _: OsString, _: OsString) -> io::Result<()> {
    Err(io::Error::other(
        "askpass peer credentials are unavailable on this platform",
    ))
}

#[cfg(not(unix))]
#[derive(Clone, Debug)]
pub struct Client;

#[cfg(not(unix))]
pub struct Grant;

#[cfg(not(unix))]
impl Client {
    pub fn register(&self) -> Grant {
        Grant
    }
}

#[cfg(not(unix))]
impl Grant {
    pub fn environment(&self) -> [(OsString, OsString); 0] {
        []
    }
    pub fn started(&self, _: u32) {}
}

#[cfg(not(unix))]
pub struct Server;

#[cfg(not(unix))]
impl Server {
    pub fn initialize(
        _: &tokio::runtime::Runtime,
        _: PathBuf,
    ) -> io::Result<(Self, mpsc::Receiver<Event>)> {
        Err(io::Error::other(
            "askpass peer credentials are unavailable on this platform",
        ))
    }

    pub fn client(&self) -> Client {
        Client
    }
}

pub fn prompt_text(prompt: &str) -> (String, bool) {
    struct Plain(String);
    impl vte::Perform for Plain {
        fn print(&mut self, character: char) {
            self.0.push(character);
        }
        fn execute(&mut self, _: u8) {
            self.0.push(' ');
        }
    }
    let mut plain = Plain(String::new());
    vte::Parser::new().advance(&mut plain, prompt.as_bytes());
    let plain = plain.0;
    let lowercase = plain.to_lowercase();
    let secret = !["username", "user name", "login"]
        .iter()
        .any(|needle| lowercase.contains(needle));
    let plain: String = plain
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let mut text = plain.trim().to_owned();
    if text.is_empty() {
        text = "askpass: ".into();
    } else if text.ends_with(':') {
        text.push(' ');
    }
    if text.chars().count() > 200 {
        text = text.chars().take(200).chain(std::iter::once('…')).collect();
    }
    (text, secret)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_sanitizes_controls_and_colors_and_detects_usernames() {
        for (source, expected, secret) in [
            ("\x1b[31mPassword:\x1b[0m", "Password: ", true),
            ("  User Name:\r\n", "User Name: ", false),
            ("login for host: ", "login for host: ", false),
            ("\t\r\n", "askpass: ", true),
            ("SSH\npassphrase", "SSH passphrase", true),
        ] {
            assert_eq!(prompt_text(source), (expected.into(), secret));
        }
        assert_eq!(
            prompt_text(&"界".repeat(201)).0,
            format!("{}…", "界".repeat(200))
        );
    }
}

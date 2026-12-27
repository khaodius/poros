//! Root access the way a terminal gets it: sudo asks for the account's password, then runs
//! sftp-server as root on a channel of the account's own connection.
//!
//! The login shell runs `sh -s` (see [`super::exec`]), which reads a fixed script that finds
//! sftp-server and starts it under `sudo -k -S`. sudo writes its prompt, a marker nothing else
//! prints, to standard error and reads the password from standard input. Once sudo lets the
//! account in, `sh` prints a second marker as root on standard output and becomes sftp-server,
//! so everything on the channel after that marker is SFTP.

use std::time::Duration;

use russh::client::Msg;
use russh::{Channel, ChannelMsg};
use tokio::time::Instant;
use zeroize::Zeroizing;

use super::exec::{self, shell_quote, ScriptInput};
use crate::error::{AppError, AppResult, ErrorKind};

/// sudo may take a while: PAM waits a few seconds after a wrong password, and a directory
/// service can be slow to answer.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// What the login shell and sudo may print before sftp-server starts.
const OUTPUT_LIMIT: usize = 64 * 1024;
/// The script's word on standard error when the server has no sftp-server.
const NO_SFTP_SERVER: &str = "poros-sudo-missing-sftp-server";
/// The script's word on standard error when the server has no sudo.
const NO_SUDO: &str = "poros-sudo-missing-sudo";

/// Looks for sftp-server where sshd_config says it is, then where OpenSSH is installed on
/// Debian, Ubuntu, Fedora, RHEL, Arch, Alpine, openSUSE, Gentoo, macOS and the BSDs. `$1` is
/// the prompt and `$2` the marker. `-k` makes sudo check the password even where it would let
/// the account in without one for a while, so a wrong one is never kept.
const FIND_AND_START: &str = r#"server=
for candidate in $(sed -n 's/^[[:space:]]*[Ss]ubsystem[[:space:]][[:space:]]*sftp[[:space:]][[:space:]]*\(\/[^[:space:]]*\).*/\1/p' /etc/ssh/sshd_config 2>/dev/null) \
  /usr/lib/openssh/sftp-server /usr/libexec/openssh/sftp-server /usr/lib/ssh/sftp-server \
  /usr/libexec/ssh/sftp-server /usr/lib64/ssh/sftp-server /usr/libexec/sftp-server \
  /usr/lib/sftp-server /usr/lib/misc/sftp-server /usr/lib64/misc/sftp-server \
  /usr/local/libexec/sftp-server /usr/local/lib/sftp-server /usr/sbin/sftp-server; do
  if [ -f "$candidate" ] && [ -x "$candidate" ]; then server=$candidate; break; fi
done
if [ -z "$server" ]; then echo poros-sudo-missing-sftp-server >&2; exit 127; fi
command -v sudo >/dev/null 2>&1 || { echo poros-sudo-missing-sudo >&2; exit 127; }
exec sudo -k -S -p "$1" -- sh -c 'printf "%s\n" "$1"; exec "$2"' sh "$2" "$server""#;

/// The script `sh` runs, with its prompt and marker.
fn start_script(prompt: &str, marker: &str) -> String {
    format!(
        "set -- {} {}\n{FIND_AND_START}",
        shell_quote(prompt),
        shell_quote(marker)
    )
}

/// Starts sftp-server as root on `channel`, answering sudo's prompt with `password`, and gives
/// the channel back once SFTP can begin on it.
pub async fn start_root_sftp(
    mut channel: Channel<Msg>,
    password: &Zeroizing<String>,
) -> AppResult<Channel<Msg>> {
    if password.contains(['\n', '\r']) {
        return Err(AppError::invalid(
            "A sudo password cannot hold a line break",
        ));
    }
    let tag = uuid::Uuid::new_v4().simple();
    let mut handshake = Handshake::new(
        format!("[poros-sudo-{tag}] password:"),
        format!("poros-sudo-root-{tag}"),
    );
    exec::start_script(
        &channel,
        &start_script(&handshake.prompt, &handshake.marker),
        ScriptInput::Channel,
    )
    .await?;
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let result = loop {
        let message = match tokio::time::timeout_at(deadline, channel.wait()).await {
            Ok(message) => message,
            Err(_) => break Err(handshake.timed_out()),
        };
        match handshake.take(message) {
            Step::Wait => {}
            Step::Answer => {
                let mut line = Zeroizing::new(Vec::with_capacity(password.len() + 1));
                line.extend_from_slice(password.as_bytes());
                line.push(b'\n');
                if let Err(error) = channel.data(&line[..]).await {
                    break Err(error.into());
                }
            }
            Step::Done(outcome) => break outcome,
        }
    };
    match result {
        Ok(()) => Ok(channel),
        Err(error) => {
            // A sudo still waiting for another try reads the end of its input and gives up.
            let _ = channel.close().await;
            Err(error)
        }
    }
}

/// What to do after a message from the channel.
#[derive(Debug)]
enum Step {
    Wait,
    /// sudo asked for the password.
    Answer,
    Done(AppResult<()>),
}

/// What the channel has said so far while sudo starts.
struct Handshake {
    prompt: String,
    marker: String,
    output: Vec<u8>,
    errors: Vec<u8>,
    answered: bool,
}

impl Handshake {
    fn new(prompt: String, marker: String) -> Self {
        Self {
            prompt,
            marker,
            output: Vec::new(),
            errors: Vec::new(),
            answered: false,
        }
    }

    fn take(&mut self, message: Option<ChannelMsg>) -> Step {
        match message {
            Some(ChannelMsg::Data { data }) => self.output(&data),
            Some(ChannelMsg::ExtendedData { data, ext: 1 }) => self.error_output(&data),
            // The server would not run the command at all.
            Some(ChannelMsg::Failure) | None => Step::Done(Err(self.refusal())),
            Some(_) => Step::Wait,
        }
    }

    fn output(&mut self, data: &[u8]) -> Step {
        self.output.extend_from_slice(data);
        let marker = format!("{}\n", self.marker);
        if let Some(at) = find(&self.output, marker.as_bytes()) {
            // sftp-server says nothing before it is spoken to.
            return Step::Done(if at + marker.len() == self.output.len() {
                Ok(())
            } else {
                Err(AppError::new(
                    ErrorKind::Sftp,
                    "sftp-server started under sudo printed something unexpected",
                ))
            });
        }
        if self.output.len() > OUTPUT_LIMIT {
            return Step::Done(Err(AppError::new(
                ErrorKind::Ssh,
                "The server's login shell printed too much before sudo started",
            )));
        }
        Step::Wait
    }

    fn error_output(&mut self, data: &[u8]) -> Step {
        if self.errors.len() < OUTPUT_LIMIT {
            self.errors.extend_from_slice(data);
        }
        match count(&self.errors, self.prompt.as_bytes()) {
            0 => Step::Wait,
            1 if !self.answered => {
                self.answered = true;
                Step::Answer
            }
            1 => Step::Wait,
            // sudo asks again only when the password was wrong.
            _ => Step::Done(Err(AppError::new(
                ErrorKind::WrongPassword,
                "sudo did not accept the password",
            ))),
        }
    }

    /// Why sudo stopped before sftp-server started, from what it printed.
    fn refusal(&self) -> AppError {
        let said = self.said();
        if said.iter().any(|line| line == NO_SFTP_SERVER) {
            return AppError::unsupported(
                "The server has no sftp-server program for sudo to start as root",
            );
        }
        if said.iter().any(|line| line == NO_SUDO) {
            return AppError::unsupported("sudo is not installed on the server");
        }
        match said.last() {
            Some(line) if line.starts_with("sudo") => AppError::unsupported(line.clone()),
            Some(line) => AppError::unsupported(format!("sudo: {line}")),
            // sudo and the script always say why they stop, so another command ran instead,
            // such as the `internal-sftp` an SFTP-only account is held to.
            None => AppError::unsupported(
                "The server ran no command for sudo; it may let this account use SFTP only",
            ),
        }
    }

    fn timed_out(&self) -> AppError {
        match self.said().last() {
            // A prompt other than the password's, such as a one-time code's.
            Some(line) if !self.answered => AppError::unsupported(format!(
                "sudo asked for something other than the password: {line}"
            )),
            _ => AppError::new(ErrorKind::Timeout, "sudo did not answer in time"),
        }
    }

    /// The lines sudo and the script wrote to standard error, without prompts or retries.
    fn said(&self) -> Vec<String> {
        String::from_utf8_lossy(&self.errors)
            .replace(&self.prompt, "\n")
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && *line != "Sorry, try again.")
            .map(str::to_string)
            .collect()
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn count(haystack: &[u8], needle: &[u8]) -> usize {
    let mut found = 0;
    let mut rest = haystack;
    while let Some(at) = find(rest, needle) {
        found += 1;
        rest = &rest[at + needle.len()..];
    }
    found
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;

    fn started() -> Handshake {
        Handshake::new("[p] password:".into(), "root-marker".into())
    }

    fn stdout(text: &str) -> Option<ChannelMsg> {
        Some(ChannelMsg::Data {
            data: Bytes::copy_from_slice(text.as_bytes()),
        })
    }

    fn stderr(text: &str) -> Option<ChannelMsg> {
        Some(ChannelMsg::ExtendedData {
            data: Bytes::copy_from_slice(text.as_bytes()),
            ext: 1,
        })
    }

    fn failure(step: Step) -> AppError {
        match step {
            Step::Done(Err(error)) => error,
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[test]
    fn answers_the_prompt_once_then_starts_after_the_marker() {
        let mut handshake = started();
        assert!(matches!(
            handshake.take(stdout("motd from .bashrc\n")),
            Step::Wait
        ));
        assert!(matches!(handshake.take(stderr("[p] pass")), Step::Wait));
        assert!(matches!(handshake.take(stderr("word:")), Step::Answer));
        assert!(matches!(handshake.take(stdout("root-mar")), Step::Wait));
        assert!(matches!(
            handshake.take(stdout("ker\n")),
            Step::Done(Ok(()))
        ));
    }

    #[test]
    fn starts_without_a_prompt_where_sudo_asks_for_none() {
        let mut handshake = started();
        assert!(matches!(
            handshake.take(stdout("root-marker\n")),
            Step::Done(Ok(()))
        ));
    }

    #[test]
    fn a_second_prompt_means_a_wrong_password() {
        let mut handshake = started();
        assert!(matches!(
            handshake.take(stderr("[p] password:")),
            Step::Answer
        ));
        let error = failure(handshake.take(stderr("\nSorry, try again.\n[p] password:")));
        assert_eq!(error.kind, ErrorKind::WrongPassword);
    }

    #[test]
    fn says_why_sudo_refused() {
        let mut handshake = started();
        assert!(matches!(
            handshake.take(stderr("[p] password:")),
            Step::Answer
        ));
        handshake.take(stderr(
            "\nporos is not in the sudoers file.  This incident will be reported.\n",
        ));
        handshake.take(Some(ChannelMsg::ExitStatus { exit_status: 1 }));
        let error = failure(handshake.take(None));
        assert_eq!(error.kind, ErrorKind::Unsupported);
        assert_eq!(
            error.message,
            "sudo: poros is not in the sudoers file.  This incident will be reported."
        );

        let mut handshake = started();
        handshake.take(stderr("sudo: sorry, you must have a tty to run sudo\n"));
        let error = failure(handshake.take(None));
        assert_eq!(
            error.message,
            "sudo: sorry, you must have a tty to run sudo"
        );
    }

    #[test]
    fn names_what_the_server_lacks() {
        for (said, expected) in [
            (NO_SUDO, "sudo is not installed"),
            (NO_SFTP_SERVER, "no sftp-server program"),
        ] {
            let mut handshake = started();
            handshake.take(stderr(&format!("{said}\n")));
            handshake.take(Some(ChannelMsg::ExitStatus { exit_status: 127 }));
            let error = failure(handshake.take(None));
            assert!(error.message.contains(expected), "{}", error.message);
        }
        let error = failure(started().take(Some(ChannelMsg::Failure)));
        assert!(error.message.contains("SFTP only"), "{}", error.message);
        let mut handshake = started();
        handshake.take(Some(ChannelMsg::ExitStatus { exit_status: 1 }));
        let error = failure(handshake.take(None));
        assert!(error.message.contains("SFTP only"), "{}", error.message);
    }

    #[test]
    fn another_prompt_is_not_answered_with_the_password() {
        let mut handshake = started();
        assert!(matches!(
            handshake.take(stderr("Verification code: ")),
            Step::Wait
        ));
        let error = handshake.timed_out();
        assert_eq!(error.kind, ErrorKind::Unsupported);
        assert!(
            error.message.ends_with("Verification code:"),
            "{}",
            error.message
        );
    }

    #[test]
    fn anything_after_the_marker_is_refused() {
        let mut handshake = started();
        let error = failure(handshake.take(stdout("root-marker\nextra")));
        assert_eq!(error.kind, ErrorKind::Sftp);
    }

    #[test]
    fn counts_prompts_across_the_output() {
        assert_eq!(count(b"ab ab ab", b"ab"), 3);
        assert_eq!(count(b"a", b"ab"), 0);
    }

    /// The script, run by a local `sh` with a stand-in `sudo` that checks how it is called,
    /// prints the marker as "root" and then becomes the sftp-server it found.
    #[cfg(unix)]
    #[test]
    fn the_script_starts_the_server_it_finds_under_sudo() {
        use std::io::{Read, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};

        let folder = tempfile::tempdir().unwrap();
        let executable = |name: &str, body: &str| {
            let path = folder.path().join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        executable(
            "sudo",
            "#!/bin/sh\n[ \"$1 $2 $3 $5\" = '-k -S -p --' ] || exit 9\nprintf '%s' \"$4\" >&2\n\
             read -r password\n[ \"$password\" = secret ] || exit 8\nshift 5\nexec \"$@\"\n",
        );
        let server = executable("sftp-server", "#!/bin/sh\nhead -c 4\n");
        let script = start_script("PROMPT:", "MARKER")
            .replace("/etc/ssh/sshd_config", "/nonexistent/sshd_config")
            .replace(
                "/usr/lib/openssh/sftp-server ",
                &format!("{} ", server.display()),
            );
        let mut shell = Command::new("sh")
            .arg("-s")
            .env("PATH", format!("{}:/usr/bin:/bin", folder.path().display()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = shell.stdin.take().unwrap();
        let mut errors = shell.stderr.take().unwrap();
        let mut output = shell.stdout.take().unwrap();
        input
            .write_all(exec::script_input(&script, ScriptInput::Channel).as_bytes())
            .unwrap();
        input.flush().unwrap();
        // As over a channel, the password goes once sudo asks for it, and SFTP once the marker
        // is back: `sh` may read ahead whatever is waiting when it reads the script.
        let mut prompt = [0; 7];
        errors.read_exact(&mut prompt).unwrap();
        assert_eq!(&prompt, b"PROMPT:");
        input.write_all(b"secret\n").unwrap();
        input.flush().unwrap();
        let mut marker = [0; 7];
        output.read_exact(&mut marker).unwrap();
        assert_eq!(&marker, b"MARKER\n");
        input.write_all(b"SFTPmore").unwrap();
        drop(input);
        let mut served = String::new();
        output.read_to_string(&mut served).unwrap();
        assert_eq!(served, "SFTP");
        assert!(shell.wait().unwrap().success());
    }
}

// SPDX-License-Identifier: GPL-3.0-only

//! Fingerprint unlock for the session locker.
//!
//! When the user has enrolled fingerprints, the locker runs two PAM
//! transactions at once: the password on [`PASSWORD_SERVICE`], whose stack
//! has no `pam_fprintd`, and the fingerprint on [`FINGERPRINT_SERVICE`].
//! Whichever succeeds first unlocks the session.
//!
//! The fingerprint transaction runs in a worker process (this executable with
//! [`WORKER_ARG`]). `pam_fprintd` blocks until a finger is read or it times
//! out and cannot be interrupted from inside PAM, so the locker stops it by
//! killing the worker. fprintd then sees its client leave the bus and releases
//! the sensor, so `sudo` and other prompts can use it right after unlocking.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};

/// Password-only PAM service for the locker. Installed by distributions that
/// want fingerprint and password to run in parallel.
pub const PASSWORD_SERVICE: &str = "cosmic-greeter-password";
/// Fingerprint-only PAM service, as shipped by Fedora's authselect profiles.
pub const FINGERPRINT_SERVICE: &str = "fingerprint-auth";
/// Argument that runs this executable as the fingerprint PAM worker.
pub const WORKER_ARG: &str = "--fingerprint-pam";

/// Fingerprint attempts that found no match before fingerprint unlock stops
/// until the next lock. `pam_fprintd` allows several tries per attempt.
const MAX_NO_MATCH: u32 = 2;
/// Fingerprint attempts that failed quickly before fingerprint unlock stops.
const MAX_ERRORS: u32 = 3;
/// An "unavailable" result after at least this long is a verify timeout,
/// which simply restarts. A faster one means the sensor or fprintd failed.
const TIMEOUT_THRESHOLD: Duration = Duration::from_secs(5);

const EXIT_UNAVAILABLE: i32 = 2;
const EXIT_NO_MATCH: i32 = 3;

fn pam_service_exists(name: &str) -> bool {
    ["/etc/pam.d", "/usr/lib/pam.d"]
        .iter()
        .any(|dir| Path::new(dir).join(name).is_file())
}

/// Whether the password-only PAM service is installed.
pub fn password_service_available() -> bool {
    pam_service_exists(PASSWORD_SERVICE)
}

/// Whether `username` has fingerprints enrolled on the default fprintd device
/// and the fingerprint PAM service exists. Any error counts as "no".
pub async fn enrolled(username: &str) -> bool {
    if !pam_service_exists(FINGERPRINT_SERVICE) {
        return false;
    }

    async fn list(username: &str) -> zbus::Result<Vec<String>> {
        let connection = zbus::Connection::system().await?;
        let device: zbus::OwnedObjectPath = connection
            .call_method(
                Some("net.reactivated.Fprint"),
                "/net/reactivated/Fprint/Manager",
                Some("net.reactivated.Fprint.Manager"),
                "GetDefaultDevice",
                &(),
            )
            .await?
            .body()
            .deserialize()?;
        connection
            .call_method(
                Some("net.reactivated.Fprint"),
                device.as_str(),
                Some("net.reactivated.Fprint.Device"),
                "ListEnrolledFingers",
                &(username,),
            )
            .await?
            .body()
            .deserialize()
    }

    match tokio::time::timeout(Duration::from_secs(5), list(username)).await {
        Ok(Ok(fingers)) => !fingers.is_empty(),
        Ok(Err(err)) => {
            tracing::info!("fingerprint unlock unavailable: {err}");
            false
        }
        Err(_) => {
            tracing::info!("fingerprint unlock unavailable: fprintd timed out");
            false
        }
    }
}

/// Result of one fingerprint PAM transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Authenticated,
    /// fprintd timed out or could not read the sensor.
    Unavailable,
    /// The fingerprint did not match.
    NoMatch,
    /// Any other failure, including a crashed worker.
    Error,
}

impl Outcome {
    fn from_exit_code(code: Option<i32>) -> Self {
        match code {
            Some(0) => Self::Authenticated,
            Some(EXIT_UNAVAILABLE) => Self::Unavailable,
            Some(EXIT_NO_MATCH) => Self::NoMatch,
            _ => Self::Error,
        }
    }
}

/// What the locker does after a fingerprint attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Next {
    Unlock,
    Retry(Duration),
    Stop,
}

/// Decides when to retry fingerprint unlock and when to give up until the
/// next lock, so a missing or broken sensor cannot loop forever.
#[derive(Debug, Default)]
pub struct RetryPolicy {
    no_match: u32,
    errors: u32,
}

impl RetryPolicy {
    pub fn next(&mut self, outcome: Outcome, attempt: Duration) -> Next {
        match outcome {
            Outcome::Authenticated => Next::Unlock,
            Outcome::Unavailable if attempt >= TIMEOUT_THRESHOLD => {
                // Nobody touched the sensor. Keep listening.
                self.errors = 0;
                Next::Retry(Duration::from_millis(250))
            }
            Outcome::NoMatch => {
                self.errors = 0;
                self.no_match += 1;
                if self.no_match >= MAX_NO_MATCH {
                    Next::Stop
                } else {
                    Next::Retry(Duration::from_secs(1))
                }
            }
            Outcome::Unavailable | Outcome::Error => {
                self.errors += 1;
                if self.errors >= MAX_ERRORS {
                    Next::Stop
                } else {
                    Next::Retry(Duration::from_secs(2))
                }
            }
        }
    }
}

/// A line from the worker's stdout.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkerLine {
    Info(String),
    Error(String),
}

pub fn parse_worker_line(line: &str) -> Option<WorkerLine> {
    let (kind, text) = line.split_once(' ').unwrap_or((line, ""));
    let text = text.trim().to_string();
    match kind {
        "INFO" => Some(WorkerLine::Info(text)),
        "ERROR" => Some(WorkerLine::Error(text)),
        _ => None,
    }
}

/// Run one fingerprint PAM transaction in a worker process. `on_line` gets
/// each PAM message as it arrives. Dropping the future kills the worker.
pub async fn attempt(mut on_line: impl FnMut(WorkerLine)) -> Outcome {
    let mut child = match tokio::process::Command::new("/proc/self/exe")
        .arg(WORKER_ARG)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            tracing::warn!(%err, "could not run fingerprint PAM worker");
            return Outcome::Error;
        }
    };

    if let Some(stdout) = child.stdout.take() {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(line) = parse_worker_line(&line) {
                on_line(line);
            }
        }
    }

    match child.wait().await {
        Ok(status) => Outcome::from_exit_code(status.code()),
        Err(err) => {
            tracing::warn!(%err, "fingerprint PAM worker failed");
            Outcome::Error
        }
    }
}

struct WorkerConversation;

impl WorkerConversation {
    fn print(kind: &str, msg: &std::ffi::CStr) {
        use std::io::Write;
        let text = msg.to_string_lossy().replace('\n', " ");
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{kind} {text}");
        let _ = stdout.flush();
    }
}

impl pam_client::ConversationHandler for WorkerConversation {
    fn prompt_echo_on(
        &mut self,
        _msg: &std::ffi::CStr,
    ) -> Result<std::ffi::CString, pam_client::ErrorCode> {
        // The fingerprint stack must not ask for typed input.
        Err(pam_client::ErrorCode::CONV_ERR)
    }
    fn prompt_echo_off(
        &mut self,
        _msg: &std::ffi::CStr,
    ) -> Result<std::ffi::CString, pam_client::ErrorCode> {
        Err(pam_client::ErrorCode::CONV_ERR)
    }
    fn text_info(&mut self, msg: &std::ffi::CStr) {
        Self::print("INFO", msg);
    }
    fn error_msg(&mut self, msg: &std::ffi::CStr) {
        Self::print("ERROR", msg);
    }
}

/// Entry point of the fingerprint PAM worker. Authenticates the current user
/// on [`FINGERPRINT_SERVICE`] and reports the result in the exit code.
pub fn run_worker() -> i32 {
    let Some(user) = pwd::Passwd::current_user() else {
        return EXIT_UNAVAILABLE;
    };
    if user.uid == 0 || user.name == "cosmic-greeter" {
        return EXIT_UNAVAILABLE;
    }

    use pam_client::{Context, ErrorCode, Flag};
    let result = Context::new(FINGERPRINT_SERVICE, Some(&user.name), WorkerConversation).and_then(
        |mut context| {
            context.authenticate(Flag::NONE)?;
            context.acct_mgmt(Flag::NONE)
        },
    );

    match result {
        Ok(()) => 0,
        Err(err) => match err.code() {
            ErrorCode::AUTHINFO_UNAVAIL => EXIT_UNAVAILABLE,
            ErrorCode::AUTH_ERR | ErrorCode::MAXTRIES => EXIT_NO_MATCH,
            _ => 1,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUICK: Duration = Duration::from_millis(100);
    const SLOW: Duration = Duration::from_secs(30);

    #[test]
    fn success_unlocks() {
        let mut policy = RetryPolicy::default();
        assert_eq!(policy.next(Outcome::Authenticated, QUICK), Next::Unlock);
    }

    #[test]
    fn timeouts_retry_forever() {
        let mut policy = RetryPolicy::default();
        for _ in 0..100 {
            assert!(matches!(
                policy.next(Outcome::Unavailable, SLOW),
                Next::Retry(_)
            ));
        }
    }

    #[test]
    fn repeated_no_match_stops() {
        let mut policy = RetryPolicy::default();
        assert!(matches!(
            policy.next(Outcome::NoMatch, QUICK),
            Next::Retry(_)
        ));
        assert_eq!(policy.next(Outcome::NoMatch, QUICK), Next::Stop);
    }

    #[test]
    fn fast_failures_stop_and_timeouts_reset_them() {
        let mut policy = RetryPolicy::default();
        assert!(matches!(policy.next(Outcome::Error, QUICK), Next::Retry(_)));
        assert!(matches!(
            policy.next(Outcome::Unavailable, QUICK),
            Next::Retry(_)
        ));
        // A real timeout means the sensor works; the error streak resets.
        assert!(matches!(
            policy.next(Outcome::Unavailable, SLOW),
            Next::Retry(_)
        ));
        assert!(matches!(policy.next(Outcome::Error, QUICK), Next::Retry(_)));
        assert!(matches!(policy.next(Outcome::Error, QUICK), Next::Retry(_)));
        assert_eq!(policy.next(Outcome::Error, QUICK), Next::Stop);
    }

    #[test]
    fn exit_codes_map_to_outcomes() {
        assert_eq!(Outcome::from_exit_code(Some(0)), Outcome::Authenticated);
        assert_eq!(
            Outcome::from_exit_code(Some(EXIT_UNAVAILABLE)),
            Outcome::Unavailable
        );
        assert_eq!(
            Outcome::from_exit_code(Some(EXIT_NO_MATCH)),
            Outcome::NoMatch
        );
        assert_eq!(Outcome::from_exit_code(Some(1)), Outcome::Error);
        // Killed by a signal.
        assert_eq!(Outcome::from_exit_code(None), Outcome::Error);
    }

    #[test]
    fn worker_lines_parse() {
        assert_eq!(
            parse_worker_line("INFO Place your finger on the reader"),
            Some(WorkerLine::Info("Place your finger on the reader".into()))
        );
        assert_eq!(
            parse_worker_line("ERROR Failed to match fingerprint"),
            Some(WorkerLine::Error("Failed to match fingerprint".into()))
        );
        assert_eq!(parse_worker_line("garbage"), None);
    }
}

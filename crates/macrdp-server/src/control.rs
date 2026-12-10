//! Local control channel for the menu bar icon: a Unix socket in the user's
//! config folder (which only that user can open). One command per connection:
//!
//!   `list`             one line per connected client, tab-separated:
//!                      id, address, seconds connected, desktop size,
//!                      1 if this client's request set that size (else 0)
//!   `disconnect <id>`  ends that client's session: `ok` or `not found`

use crate::shared_display::{SharedDisplay, Size};
use ironrdp_server::Sessions;
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

pub fn socket_path() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".config").join("macrdp").join("control.sock"))
}

/// Starts answering on the control socket. Not fatal if it can't: the server
/// works without it, only the menu can't list or disconnect clients.
pub fn serve(sessions: Sessions, display: SharedDisplay, default_size: Size) {
    let Some(path) = socket_path() else { return };
    let _ = std::fs::remove_file(&path); // left over from the previous run
    let listener = match tokio::net::UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(e) => {
            tracing::warn!("Control socket {} unavailable: {e}", path.display());
            return;
        }
    };
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { continue };
            let (reader, mut writer) = stream.into_split();
            let mut command = String::new();
            // Commands are short; don't buffer whatever else a client sends
            if BufReader::new(reader).take(256).read_line(&mut command).await.is_err() {
                continue;
            }
            let _ = writer.write_all(respond(&command, &sessions, &display, default_size).as_bytes()).await;
        }
    });
}

fn respond(command: &str, sessions: &Sessions, display: &SharedDisplay, default_size: Size) -> String {
    let (width, height) = display.size().unwrap_or(default_size);
    let size_setter = display.size_setter();
    let mut words = command.split_whitespace();
    match (words.next(), words.next()) {
        (Some("list"), None) => sessions
            .list()
            .iter()
            .map(|s| {
                let secs = s.since.elapsed().map(|d| d.as_secs()).unwrap_or(0);
                let sets_size = u8::from(size_setter == Some(s.peer));
                format!("{}\t{}\t{secs}\t{width}x{height}\t{sets_size}\n", s.id, s.peer.ip())
            })
            .collect(),
        (Some("disconnect"), Some(id)) => match id.parse() {
            Ok(id) if sessions.disconnect(id) => {
                tracing::info!(id, "Disconnect requested on the control socket");
                "ok\n".into()
            }
            _ => "not found\n".into(),
        },
        _ => "unknown command\n".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_commands() {
        let (sessions, display) = (Sessions::default(), SharedDisplay::new());
        let ask = |command| respond(command, &sessions, &display, (1920, 1080));
        assert_eq!(ask("list\n"), "");
        assert_eq!(ask("disconnect 7\n"), "not found\n");
        assert_eq!(ask("disconnect x\n"), "not found\n");
        assert_eq!(ask("list extra\n"), "unknown command\n");
        assert_eq!(ask(""), "unknown command\n");
    }
}

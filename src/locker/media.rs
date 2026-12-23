// SPDX-License-Identifier: GPL-3.0-only

//! Media players and the lock screen.
//!
//! A video that nobody can see pauses when the session is locked. Music goes on, as on a phone.

use std::collections::HashMap;
use std::time::Duration;
use zbus::Connection;
use zbus::fdo::DBusProxy;
use zbus::zvariant::OwnedValue;

const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";

/// Players do not say whether they show a video. Music has an album, videos and streams have none.
fn is_music(metadata: &HashMap<String, OwnedValue>) -> bool {
    metadata
        .get("xesam:album")
        .and_then(|album| album.downcast_ref::<&str>().ok())
        .is_some_and(|album| !album.trim().is_empty())
}

/// Pause every player that plays something else than music.
pub async fn pause_videos() {
    if let Err(err) = pause_all().await {
        tracing::warn!("cannot pause media players: {err}");
    }
}

async fn pause_all() -> zbus::Result<()> {
    let session = Connection::session().await?;
    let names = DBusProxy::new(&session).await?.list_names().await?;
    let players = names.iter().filter(|name| name.starts_with(PREFIX));
    // One that hangs does not hold up the others.
    let paused = players.map(|name| {
        let pause = pause(&session, name.as_str());
        async move {
            match tokio::time::timeout(Duration::from_secs(3), pause).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => tracing::warn!("cannot pause {name}: {err}"),
                Err(_) => tracing::warn!("cannot pause {name}: no answer"),
            }
        }
    });
    futures_util::future::join_all(paused).await;
    Ok(())
}

async fn pause(session: &Connection, name: &str) -> zbus::Result<()> {
    let properties = "org.freedesktop.DBus.Properties";
    let reply = session
        .call_method(Some(name), PATH, Some(properties), "GetAll", &(PLAYER))
        .await?;
    let player: HashMap<String, OwnedValue> = reply.body().deserialize()?;
    let playing = player
        .get("PlaybackStatus")
        .and_then(|status| status.downcast_ref::<&str>().ok())
        .is_some_and(|status| status == "Playing");
    let metadata = player
        .get("Metadata")
        .and_then(|metadata| metadata.try_clone().ok())
        .and_then(|metadata| metadata.try_into().ok())
        .unwrap_or_default();
    if playing && !is_music(&metadata) {
        session
            .call_method(Some(name), PATH, Some(PLAYER), "Pause", &())
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::Value;

    #[test]
    fn music_has_an_album() {
        let with = |album: &str| {
            let album = Value::from(album).try_to_owned().unwrap();
            HashMap::from([("xesam:album".to_owned(), album)])
        };
        assert!(is_music(&with("Rain Sounds")));
        // As Brave does for a video
        assert!(!is_music(&with("")));
        assert!(!is_music(&HashMap::new()));
    }
}

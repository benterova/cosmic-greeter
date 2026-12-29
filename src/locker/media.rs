// SPDX-License-Identifier: GPL-3.0-only

//! Media players and the lock screen.
//!
//! A video that nobody can see pauses when the session is locked. Music, audiobooks and YouTFast go on, as on an iPad.
//! What is started on the lock screen plays on: only the moment of locking pauses.
//! The resting page shows the player that matters, which this module follows on the session bus.
//! Players are other programs: every answer has a time limit, and nothing here runs in the
//! thread that draws.

use cosmic::iced::futures::channel::mpsc;
use cosmic::iced::futures::{FutureExt, SinkExt, StreamExt, future::BoxFuture};
use cosmic::iced::{Subscription, stream};
use cosmic::widget::image::Handle;
use futures_util::stream::FuturesUnordered;
use std::any::TypeId;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tokio::time::{Instant, sleep_until, timeout};
use zbus::fdo::{DBusProxy, PropertiesProxy};
use zbus::message::Type;
use zbus::names::{BusName, InterfaceName};
use zbus::{Connection, MatchRule, MessageStream, OwnedVariant};

const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
/// A player that does not answer for this long is left out.
const ANSWER: Duration = Duration::from_secs(2);
/// Changes that follow each other this quickly are drawn once.
const SETTLE: Duration = Duration::from_millis(50);
/// Width and height of a cover in pixels, enough for the card on a dense screen.
const COVER: u32 = 160;

/// What the card shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Media {
    /// Unique name of the player on the bus.
    player: String,
    pub title: String,
    pub artist: String,
    pub cover: Option<Handle>,
    pub playing: bool,
    pub can_toggle: bool,
    pub can_next: bool,
    pub can_previous: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Command {
    PlayPause,
    Next,
    Previous,
}

/// What a player plays, as far as locking is concerned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Sound,
    Video,
}

/// Players do not say whether they show a video, so the known ones are told apart by `name`, their name on the bus.
/// Of the others, a file tells it by its ending. Else music has an album, videos and streams have none.
fn kind(name: &str, metadata: &HashMap<String, OwnedVariant>) -> Kind {
    let name = name.strip_prefix(PREFIX).unwrap_or(name).to_lowercase();
    let is = |app: &str| {
        let rest = name.strip_prefix(app);
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(".instance"))
    };
    // Tsukimi has a player for music and one for films and series. The latter names the series as album.
    let tsukimi = ["io.github.cosmic_ext.tsukimitablet", "moe.tsuna.tsukimi"];
    if tsukimi.iter().any(|app| is(&format!("{app}.mpv"))) || is("stremio") {
        return Kind::Video;
    }
    // YouTFast goes on without pictures.
    if tsukimi.iter().any(|app| is(app)) || ["spotifast", "audiobooks", "youtfast"].iter().any(|app| is(app)) {
        return Kind::Sound;
    }
    let text = |key: &str| {
        let value = metadata.get(key);
        value
            .and_then(|value| value.downcast_ref::<&str>().ok())
            .unwrap_or_default()
    };
    if let Some(path) = file_path(text("xesam:url")) {
        let ending = path.extension().and_then(|ending| ending.to_str());
        match ending.unwrap_or_default().to_lowercase().as_str() {
            "mkv" | "mp4" | "m4v" | "webm" | "avi" | "mov" | "ts" | "m2ts" | "mpg" | "mpeg" | "ogv"
            | "wmv" | "flv" | "3gp" => return Kind::Video,
            "mp3" | "m4a" | "m4b" | "flac" | "opus" | "ogg" | "oga" | "wav" | "aac" | "wma"
            | "mka" => return Kind::Sound,
            _ => {}
        }
    }
    if text("xesam:album").trim().is_empty() {
        Kind::Video
    } else {
        Kind::Sound
    }
}

/// Pause every player that plays a video.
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
    let player: HashMap<String, OwnedVariant> = reply.body().deserialize()?;
    let playing = player
        .get("PlaybackStatus")
        .and_then(|status| status.downcast_ref::<&str>().ok())
        .is_some_and(|status| status == "Playing");
    let metadata = player
        .get("Metadata")
        .and_then(|metadata| metadata.try_clone().ok())
        .and_then(|metadata| metadata.try_into().ok())
        .unwrap_or_default();
    if playing && kind(name, &metadata) == Kind::Video {
        session
            .call_method(Some(name), PATH, Some(PLAYER), "Pause", &())
            .await?;
    }
    Ok(())
}

/// Pass a tap on a button to its player.
pub async fn control(media: Media, command: Command) {
    let method = match command {
        Command::PlayPause => "PlayPause",
        Command::Next => "Next",
        Command::Previous => "Previous",
    };
    let player = media.player.as_str();
    let call = async {
        Connection::session()
            .await?
            .call_method(Some(player), PATH, Some(PLAYER), method, &())
            .await
    };
    match timeout(ANSWER, call).await {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => tracing::warn!("{method} failed: {err}"),
        Err(_) => tracing::warn!("{method} failed: no answer"),
    }
}

/// The player to show, whenever that changes.
pub fn subscription() -> Subscription<Option<Media>> {
    struct Players;
    Subscription::run_with(TypeId::of::<Players>(), |_| {
        stream::channel(4, |mut events| async move {
            if let Err(err) = follow(&mut events).await {
                tracing::warn!("cannot follow media players: {err}");
            }
            _ = events.send(None).await;
            futures_util::future::pending().await
        })
    })
}

/// A cover and the file it was read from.
type Cover = ((PathBuf, SystemTime, u64), Option<Handle>);

struct Player {
    name: String,
    /// Its unique name, which is the sender of its signals.
    owner: String,
    media: Option<Media>,
    cover: Option<Cover>,
    /// It was asked for its state.
    reading: bool,
    /// It changed after it was asked.
    again: bool,
}

type Answer = (String, String, Option<(Media, Option<Cover>)>);
type Reads = FuturesUnordered<BoxFuture<'static, Answer>>;

impl Player {
    fn new(name: &str, owner: &str) -> Self {
        Self {
            name: name.to_owned(),
            owner: owner.to_owned(),
            media: None,
            cover: None,
            reading: false,
            again: false,
        }
    }

    /// Ask for the state, but never twice at once.
    fn read(&mut self, session: &Connection, reads: &Reads) {
        if self.reading {
            self.again = true;
            return;
        }
        self.reading = true;
        self.again = false;
        let session = session.clone();
        let (name, owner, cover) = (self.name.clone(), self.owner.clone(), self.cover.clone());
        reads.push(
            async move {
                let player = read(&session, &owner, cover).await;
                (name, owner, player)
            }
            .boxed(),
        );
    }
}

/// What plays wins, and among those the one that started last. It is at the end of the list.
fn current(players: &[Player]) -> Option<&Media> {
    let titled = || {
        let media = players.iter().rev().filter_map(|p| p.media.as_ref());
        media.filter(|media| !media.title.is_empty())
    };
    titled()
        .find(|media| media.playing)
        .or_else(|| titled().next())
}

async fn follow(events: &mut mpsc::Sender<Option<Media>>) -> zbus::Result<()> {
    let session = Connection::session().await?;
    let dbus = DBusProxy::new(&session).await?;
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .path(PATH)
        .build()?;
    let mut changes = MessageStream::for_match_rule(rule, &session, None).await?;
    let mut owners = dbus.receive_name_owner_changed().await?;

    let reads = Reads::new();
    futures_util::pin_mut!(reads);
    let mut players: Vec<Player> = Vec::new();
    for name in dbus.list_names().await? {
        if name.starts_with(PREFIX)
            && let Ok(owner) = dbus.get_name_owner(name.as_ref()).await
        {
            let mut player = Player::new(name.as_str(), owner.as_str());
            player.read(&session, &reads);
            players.push(player);
        }
    }

    let mut shown: Option<Media> = None;
    let mut settled: Option<Instant> = None;
    loop {
        if current(&players) == shown.as_ref() {
            settled = None;
        } else if settled.is_none() {
            settled = Some(Instant::now() + SETTLE);
        }
        tokio::select! {
            () = sleep_until(settled.unwrap_or_else(Instant::now)), if settled.is_some() => {
                shown = current(&players).cloned();
                if events.send(shown.clone()).await.is_err() {
                    return Ok(());
                }
            }
            change = owners.next() => {
                let Some(change) = change else { return Ok(()) };
                let Ok(args) = change.args() else { continue };
                let name = args.name().as_str();
                if !name.starts_with(PREFIX) {
                    continue;
                }
                players.retain(|player| player.name != name);
                if let Some(owner) = args.new_owner().as_ref() {
                    let mut player = Player::new(name, owner.as_str());
                    player.read(&session, &reads);
                    players.push(player);
                }
            }
            change = changes.next() => {
                let Some(change) = change else { return Ok(()) };
                let Ok(change) = change else { continue };
                let header = change.header();
                let Some(sender) = header.sender() else { continue };
                for player in players.iter_mut().filter(|p| p.owner == sender.as_str()) {
                    player.read(&session, &reads);
                }
            }
            Some((name, owner, answer)) = reads.next(), if !reads.is_empty() => {
                let known = players.iter().position(|p| p.name == name && p.owner == owner);
                let Some(at) = known else { continue };
                let player = &mut players[at];
                player.reading = false;
                let was_playing = player.media.as_ref().is_some_and(|media| media.playing);
                // One that gave no answer is not shown until it does.
                (player.media, player.cover) = answer.map_or((None, None), |(media, cover)| (Some(media), cover));
                let started = !was_playing && player.media.as_ref().is_some_and(|media| media.playing);
                if player.again {
                    player.read(&session, &reads);
                }
                if started {
                    let player = players.remove(at);
                    players.push(player);
                }
            }
        }
    }
}

async fn read(
    session: &Connection,
    owner: &str,
    old: Option<Cover>,
) -> Option<(Media, Option<Cover>)> {
    let properties = async {
        let properties = PropertiesProxy::builder(session)
            .destination(BusName::try_from(owner.to_owned()).ok()?)
            .path(PATH)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .ok()?;
        let player = InterfaceName::from_static_str(PLAYER).ok()?;
        properties.get_all(player).await.ok()
    };
    let player = timeout(ANSWER, properties).await.ok()??;
    let (mut media, art) = describe(owner, &player);
    let cover = match art {
        Some(path) => {
            let load = tokio::task::spawn_blocking(move || cover(&path, old));
            timeout(ANSWER, load)
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
        }
        None => None,
    };
    media.cover = cover.as_ref().and_then(|(_, handle)| handle.clone());
    Some((media, cover))
}

/// Turn the properties of a player into what the card shows, and the path of its cover.
fn describe(owner: &str, player: &HashMap<String, OwnedVariant>) -> (Media, Option<PathBuf>) {
    let text = |map: &HashMap<String, OwnedVariant>, key: &str| {
        map.get(key)
            .and_then(|value| value.downcast_ref::<&str>().ok())
            .unwrap_or_default()
            .to_owned()
    };
    let flag = |key: &str| {
        let value = player.get(key);
        value.and_then(|value| value.downcast_ref::<bool>().ok())
    };
    let metadata: HashMap<String, OwnedVariant> = player
        .get("Metadata")
        .and_then(|value| value.try_clone().ok())
        .and_then(|value| value.try_into().ok())
        .unwrap_or_default();
    let artists: Vec<String> = metadata
        .get("xesam:artist")
        .and_then(|value| value.try_clone().ok())
        .and_then(|value| value.try_into().ok())
        .unwrap_or_default();
    let status = text(player, "PlaybackStatus");
    let playing = status == "Playing";
    let control = flag("CanControl").unwrap_or(true);
    let toggle = if playing { "CanPause" } else { "CanPlay" };
    let media = Media {
        player: owner.to_owned(),
        title: if status == "Stopped" {
            String::new()
        } else {
            one_line(&text(&metadata, "xesam:title"), 200)
        },
        artist: one_line(&artists.join(", "), 200),
        cover: None,
        playing,
        can_toggle: control && flag(toggle).unwrap_or(true),
        can_next: control && flag("CanGoNext").unwrap_or(false),
        can_previous: control && flag("CanGoPrevious").unwrap_or(false),
    };
    (media, file_path(&text(&metadata, "mpris:artUrl")))
}

/// Text from another program, short and without line breaks.
pub fn one_line(text: &str, limit: usize) -> String {
    let text = text.chars().take(limit * 2).collect::<String>();
    let words = text.split(|c: char| c.is_whitespace() || c.is_control());
    let words: Vec<_> = words.filter(|word| !word.is_empty()).collect();
    words.join(" ").chars().take(limit).collect()
}

/// Read a cover, unless it is the `old` one. A file that is no picture gives no handle.
fn cover(path: &Path, old: Option<Cover>) -> Option<Cover> {
    const LARGEST_FILE: u64 = 32 * 1024 * 1024;
    let file = std::fs::metadata(path).ok()?;
    // A pipe or a device could block for ever.
    if !file.is_file() || file.len() > LARGEST_FILE {
        return None;
    }
    let modified = file.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let key = (path.to_owned(), modified, file.len());
    if old.as_ref().is_some_and(|(old, _)| *old == key) {
        return old;
    }
    Some((key, decode(path)))
}

fn decode(path: &Path) -> Option<Handle> {
    let mut reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let picture = reader.decode().ok()?;
    // A video has a wide preview. The card shows the middle of it.
    let side = picture.width().min(picture.height());
    let left = (picture.width() - side) / 2;
    let top = (picture.height() - side) / 2;
    let picture = picture
        .crop_imm(left, top, side, side)
        .thumbnail_exact(COVER, COVER)
        .into_rgba8();
    Some(Handle::from_rgba(COVER, COVER, picture.into_raw()))
}

/// The path of a `file://` address. Covers from the network are not loaded.
fn file_path(url: &str) -> Option<PathBuf> {
    let path = url.strip_prefix("file://")?;
    let mut bytes = Vec::with_capacity(path.len());
    let mut rest = path.as_bytes();
    while let Some((first, tail)) = rest.split_first() {
        let code = (*first == b'%')
            .then(|| tail.get(..2))
            .flatten()
            .and_then(|code| u8::from_str_radix(std::str::from_utf8(code).ok()?, 16).ok());
        bytes.push(code.unwrap_or(*first));
        rest = if code.is_some() { &tail[2..] } else { tail };
    }
    Some(PathBuf::from(String::from_utf8(bytes).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::Variant;

    #[test]
    fn videos_and_sound_are_told_apart() {
        let with = |album: Option<&str>, url: &str| {
            let mut metadata = HashMap::from([("xesam:url".to_owned(), value(url))]);
            metadata.extend(album.map(|album| ("xesam:album".to_owned(), value(album))));
            metadata
        };
        let on = |name: &str, album, url| kind(&format!("{PREFIX}{name}"), &with(album, url));
        let tsukimi = "io.github.cosmic_ext.TsukimiTablet";
        // A film, and a series, which has an album
        assert_eq!(on(&format!("{tsukimi}.mpv"), None, ""), Kind::Video);
        assert_eq!(on(&format!("{tsukimi}.mpv"), Some("A Series"), ""), Kind::Video);
        assert_eq!(on("moe.tsuna.tsukimi.mpv", Some("A Series"), ""), Kind::Video);
        assert_eq!(on("Stremio", Some("A Series"), ""), Kind::Video);
        // These go on, also without an album: a podcast, a book without chapters, a video on YouTube
        for name in [tsukimi, "spotifast", "spotifast.instance42", "audiobooks", "youtfast"] {
            assert_eq!(on(name, None, ""), Kind::Sound, "{name}");
        }
        // Brave gives an empty album for a video
        let brave = "brave.instance1234";
        assert_eq!(on(brave, Some(""), "https://example.org/watch"), Kind::Video);
        assert_eq!(on(brave, None, ""), Kind::Video);
        assert_eq!(on(brave, Some("Rain Sounds"), "https://example.org/"), Kind::Sound);
        // A player of files
        assert_eq!(on("mpv", Some("A Series"), "file:///srv/a.MKV"), Kind::Video);
        assert_eq!(on("mpv", None, "file:///srv/a%20b.mp3"), Kind::Sound);
        assert_eq!(on("youtfaster", None, ""), Kind::Video);
    }

    fn value<'a>(value: impl Into<Variant<'a>>) -> OwnedVariant {
        value.into().try_to_owned().unwrap()
    }

    fn player(name: &str, title: &str, playing: bool) -> Player {
        let status = if playing { "Playing" } else { "Paused" };
        let metadata = HashMap::from([("xesam:title", Variant::from(title))]);
        let properties = HashMap::from([
            ("PlaybackStatus".to_owned(), value(status)),
            ("Metadata".to_owned(), value(metadata)),
        ]);
        let mut player = Player::new(name, name);
        player.media = Some(describe(name, &properties).0);
        player
    }

    #[test]
    fn what_plays_is_shown() {
        let title = |players: &[Player]| current(players).map(|media| media.title.clone());
        let (a, b) = (player("a", "A", true), player("b", "B", false));
        assert_eq!(title(&[a, b]).as_deref(), Some("A"));
        let (a, b) = (player("a", "A", false), player("b", "", true));
        assert_eq!(title(&[a, b]).as_deref(), Some("A"));
        assert_eq!(title(&[player("a", "", true)]), None);
    }

    #[test]
    fn missing_buttons() {
        let mut properties = HashMap::from([
            ("PlaybackStatus".to_owned(), value("Playing")),
            ("CanPause".to_owned(), value(false)),
            ("CanPlay".to_owned(), value(true)),
            ("CanGoNext".to_owned(), value(true)),
        ]);
        let (media, art) = describe("p", &properties);
        assert!(!media.can_toggle && media.can_next && !media.can_previous && art.is_none());
        properties.insert("CanControl".to_owned(), value(false));
        assert!(!describe("p", &properties).0.can_next);
    }

    #[test]
    fn texts_are_short_and_have_one_line() {
        assert_eq!(one_line(" a\n\tb\0c ", 200), "a b c");
        assert_eq!(one_line(&"x".repeat(9000), 200).len(), 200);
    }

    #[test]
    fn addresses_become_paths() {
        let path = file_path("file:///tmp/Album%20Art/a%C3%A9.png").unwrap();
        assert_eq!(path, PathBuf::from("/tmp/Album Art/a\u{e9}.png"));
        assert_eq!(file_path("file:///a%zz"), Some(PathBuf::from("/a%zz")));
        assert_eq!(file_path("https://example.org/a.png"), None);
    }

    #[test]
    fn a_cover_must_be_a_file() {
        assert!(cover(Path::new("/dev/zero"), None).is_none());
        assert!(cover(Path::new("/tmp"), None).is_none());
        let (_, handle) = cover(Path::new("/proc/self/cmdline"), None).unwrap();
        assert!(handle.is_none());
    }
}

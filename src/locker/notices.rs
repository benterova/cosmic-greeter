// SPDX-License-Identifier: GPL-3.0-only

//! Unread notifications on the lock screen: which applications have some, and how many.
//!
//! cosmic-notifications hands notifications only to applets of the panel. The locker is none, so
//! it asks the bus for a copy of the calls that applications make to the notification service, and
//! of nothing else. Anybody can see the lock screen, so the texts are dropped where a call is
//! parsed. They are never kept, shown or logged.

use super::media::one_line;
use cosmic::desktop::{IconSourceExt, fde, load_applications};
use cosmic::iced::futures::channel::mpsc;
use cosmic::iced::futures::{SinkExt, StreamExt};
use cosmic::iced::{Subscription, stream};
use cosmic::widget::icon;
use std::any::TypeId;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, sleep_until};
use zbus::fdo::MonitoringProxy;
use zbus::message::Type;
use zbus::{Connection, MatchRule, Message, MessageStream, Variant};

const NAME: &str = "org.freedesktop.Notifications";
/// Changes that follow each other this quickly are drawn once.
const SETTLE: Duration = Duration::from_millis(100);

/// The unread notifications of one application.
#[derive(Clone, Debug)]
pub struct Group {
    pub app: Arc<App>,
    pub count: usize,
}

#[derive(Debug)]
pub struct App {
    /// The id of the application, or what it calls itself if it is not installed.
    key: String,
    pub name: String,
    pub icon: Option<icon::Handle>,
}

/// The desktop file id and the name that came with a notification.
type Names = [String; 2];

/// The applications with unread notifications, the latest first, whenever that changes.
pub fn subscription() -> Subscription<Vec<Group>> {
    struct Notices;
    Subscription::run_with(TypeId::of::<Notices>(), |_| {
        stream::channel(4, |mut events| async move {
            if let Err(err) = follow(&mut events).await {
                tracing::warn!("cannot follow notifications: {err}");
            }
            _ = events.send(Vec::new()).await;
            futures_util::future::pending().await
        })
    })
}

#[derive(Debug, PartialEq)]
enum Change {
    /// An application called the service. The answer has the id.
    Called {
        caller: String,
        serial: u32,
        names: Names,
    },
    Answered {
        caller: String,
        serial: u32,
        id: u32,
    },
    Closed(u32),
    /// The service ended, and its notifications with it.
    Gone,
}

/// Take what is needed from a message. Its texts end here.
fn parse(message: &Message) -> Option<Change> {
    let header = message.header();
    let member = header.member().map(|member| member.as_str());
    let body = message.body();
    match (message.message_type(), member) {
        (Type::MethodCall, Some("Notify")) => {
            type Notify<'a> = (
                &'a str,
                u32,
                &'a str,
                &'a str,
                &'a str,
                Vec<&'a str>,
                HashMap<&'a str, Variant<'a>>,
                i32,
            );
            let (app, _, _, _, _, _, hints, _) = body.deserialize::<Notify<'_>>().ok()?;
            // Such as the volume: shown once and not kept.
            if matches!(hints.get("transient"), Some(Variant::Bool(true))) {
                return None;
            }
            let entry = match hints.get("desktop-entry") {
                Some(Variant::Str(entry)) => one_line(entry.trim_end_matches(".desktop"), 200),
                _ => String::new(),
            };
            Some(Change::Called {
                caller: header.sender()?.to_string(),
                serial: message.primary_header().serial_num().get(),
                names: [entry, one_line(app, 80)],
            })
        }
        (Type::MethodReturn, _) => Some(Change::Answered {
            caller: header.destination()?.to_string(),
            serial: header.reply_serial()?.get(),
            id: body.deserialize().ok()?,
        }),
        (Type::Signal, Some("NotificationClosed")) => {
            let (id, _reason) = body.deserialize::<(u32, u32)>().ok()?;
            Some(Change::Closed(id))
        }
        (Type::Signal, Some("NameOwnerChanged")) => {
            let (name, old, _new) = body.deserialize::<(&str, &str, &str)>().ok()?;
            (name == NAME && !old.is_empty()).then_some(Change::Gone)
        }
        _ => None,
    }
}

#[derive(Default)]
struct Unread {
    /// The oldest first.
    list: Vec<(u32, Names)>,
    /// Calls without an answer yet.
    called: Vec<(String, u32, Names)>,
}

impl Unread {
    /// Returns whether the list changed.
    fn apply(&mut self, change: Change) -> bool {
        match change {
            Change::Called {
                caller,
                serial,
                names,
            } => {
                if self.called.len() >= 32 {
                    self.called.remove(0);
                }
                self.called.push((caller, serial, names));
                false
            }
            Change::Answered { caller, serial, id } => {
                let mut calls = self.called.iter();
                let Some(at) = calls.position(|call| call.0 == caller && call.1 == serial) else {
                    return false;
                };
                let (.., names) = self.called.remove(at);
                // An answer with a known id replaced that notification.
                self.list.retain(|(old, _)| *old != id);
                if self.list.len() >= 200 {
                    self.list.remove(0);
                }
                self.list.push((id, names));
                true
            }
            Change::Closed(id) => {
                let count = self.list.len();
                self.list.retain(|(old, _)| *old != id);
                self.list.len() != count
            }
            Change::Gone => {
                self.called.clear();
                !std::mem::take(&mut self.list).is_empty()
            }
        }
    }

    fn groups(&self, apps: &HashMap<Names, Arc<App>>) -> Vec<Group> {
        let mut groups: Vec<Group> = Vec::new();
        for (_, names) in self.list.iter().rev() {
            let Some(app) = apps.get(names) else { continue };
            match groups.iter_mut().find(|group| group.app.key == app.key) {
                Some(group) => group.count += 1,
                None => groups.push(Group {
                    app: app.clone(),
                    count: 1,
                }),
            }
        }
        groups
    }
}

async fn follow(events: &mut mpsc::Sender<Vec<Group>>) -> zbus::Result<()> {
    // A monitor can do nothing else, so it has its own connection.
    let bus = Connection::session().await?;
    let rules = [
        MatchRule::builder()
            .msg_type(Type::MethodCall)
            .interface(NAME)
            .member("Notify")
            .build()?,
        MatchRule::builder()
            .msg_type(Type::MethodReturn)
            .sender(NAME)
            .build()?,
        MatchRule::builder()
            .msg_type(Type::Signal)
            .interface(NAME)
            .member("NotificationClosed")
            .build()?,
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender("org.freedesktop.DBus")
            .member("NameOwnerChanged")
            .add_arg(NAME)
            .build()?,
    ];
    let mut messages = MessageStream::from(&bus);
    MonitoringProxy::new(&bus)
        .await?
        .become_monitor(&rules, 0)
        .await?;

    let mut unread = Unread::default();
    let mut apps: HashMap<Names, Arc<App>> = HashMap::new();
    let mut settled: Option<Instant> = None;
    loop {
        tokio::select! {
            () = sleep_until(settled.unwrap_or_else(Instant::now)), if settled.is_some() => {
                settled = None;
                apps.retain(|names, _| unread.list.iter().any(|(_, used)| used == names));
                for (_, names) in &unread.list {
                    if !apps.contains_key(names) {
                        let wanted = names.clone();
                        // This reads the desktop files.
                        let app = tokio::task::spawn_blocking(move || find_app(&wanted)).await;
                        let app = app.unwrap_or_else(|_| unknown_app(names));
                        apps.insert(names.clone(), Arc::new(app));
                    }
                }
                if events.send(unread.groups(&apps)).await.is_err() {
                    return Ok(());
                }
            }
            message = messages.next() => {
                let Some(message) = message else { return Ok(()) };
                let change = message.ok().as_ref().and_then(parse);
                if change.is_some_and(|change| unread.apply(change)) && settled.is_none() {
                    settled = Some(Instant::now() + SETTLE);
                }
            }
        }
    }
}

fn unknown_app(names: &Names) -> App {
    let [entry, name] = names;
    App {
        key: names.concat(),
        name: if name.is_empty() { entry } else { name }.clone(),
        icon: None,
    }
}

fn find_app(names: &Names) -> App {
    let locales = fde::get_languages_from_env();
    let mut found = None;
    for app in load_applications(&locales, true, None) {
        let own = [Some(&app.id), Some(&app.name), app.wm_class.as_ref()];
        let is_called = |name: &String| {
            let mut own = own.iter().flatten();
            !name.is_empty() && own.any(|own| own.eq_ignore_ascii_case(name))
        };
        // The desktop file id is surer than the name.
        if is_called(&names[0]) {
            found = Some(app);
            break;
        }
        if found.is_none() && is_called(&names[1]) {
            found = Some(app);
        }
    }
    found.map_or_else(
        || unknown_app(names),
        |app| App {
            icon: Some(app.icon.as_cosmic_icon()),
            name: one_line(&app.name, 80),
            key: app.id,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notify(names: [&str; 2], hints: &[(&str, Variant<'_>)]) -> Message {
        let hints: HashMap<&str, &Variant<'_>> = hints.iter().map(|(k, v)| (*k, v)).collect();
        let body = (
            names[1],
            0u32,
            "",
            "secret summary",
            "secret body",
            Vec::<&str>::new(),
            hints,
            -1i32,
        );
        Message::method_call("/org/freedesktop/Notifications", "Notify")
            .sender(":1.5")
            .interface(NAME)
            .build(&body)
            .unwrap()
    }

    fn unread(calls: &[(u32, &str)]) -> Unread {
        let mut unread = Unread::default();
        for (serial, (id, name)) in calls.iter().enumerate() {
            let serial = serial as u32;
            let caller = ":1.5".to_owned();
            unread.apply(Change::Called {
                caller: caller.clone(),
                serial,
                names: [String::new(), (*name).to_owned()],
            });
            assert!(unread.apply(Change::Answered {
                caller,
                serial,
                id: *id
            }));
        }
        unread
    }

    fn shown(unread: &Unread) -> Vec<(String, usize)> {
        let apps = unread.list.iter();
        let apps = apps.map(|(_, names)| (names.clone(), Arc::new(unknown_app(names))));
        let groups = unread.groups(&apps.collect()).into_iter();
        groups.map(|g| (g.app.name.clone(), g.count)).collect()
    }

    #[test]
    fn texts_are_dropped() {
        let entry = Variant::from("org.example.Mail.desktop");
        let change = parse(&notify(["", "Mail"], &[("desktop-entry", entry)])).unwrap();
        assert!(!format!("{change:?}").contains("secret"));
        let Change::Called { names, .. } = change else {
            panic!("not a call")
        };
        assert_eq!(names, ["org.example.Mail", "Mail"]);
    }

    #[test]
    fn transient_notifications_are_left_out() {
        let transient = [("transient", Variant::from(true))];
        assert_eq!(parse(&notify(["", "Volume"], &transient)), None);
    }

    #[test]
    fn grouped_by_application_and_the_latest_first() {
        let unread = unread(&[(1, "Mail"), (2, "Chat"), (3, "Mail")]);
        assert_eq!(shown(&unread), [("Mail".into(), 2), ("Chat".into(), 1)]);
    }

    #[test]
    fn replaced_and_closed() {
        let mut unread = unread(&[(1, "Mail"), (2, "Chat"), (1, "Mail")]);
        assert_eq!(shown(&unread), [("Mail".into(), 1), ("Chat".into(), 1)]);
        assert!(unread.apply(Change::Closed(1)));
        assert!(!unread.apply(Change::Closed(1)));
        assert_eq!(shown(&unread), [("Chat".into(), 1)]);
        assert!(unread.apply(Change::Gone));
        assert!(shown(&unread).is_empty());
    }
}

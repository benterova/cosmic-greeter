// SPDX-License-Identifier: GPL-3.0-only

//! Lock screen for tablets, used when `tablet_mode` is set in the
//! `com.system76.CosmicGreeter` config.
//!
//! It is another view of the same lock: PAM still asks for a secret, and the
//! number pad only types characters into that prompt. Nothing here stores,
//! checks or logs what was typed.

use cosmic::app::Task;
use cosmic::cctk::wayland_protocols::xdg::shell::client::xdg_positioner::Gravity;
use cosmic::iced::keyboard::{Key as KeyboardKey, Modifiers, key::Named};
use cosmic::iced::runtime::core::window::Id as SurfaceId;
use cosmic::iced::runtime::platform_specific::wayland::subsurface::SctkSubsurfaceSettings;
use cosmic::iced::{Alignment, Length, Point, Rectangle, Size, Subscription};
use cosmic::{Application, Element, surface, theme, widget};
use std::collections::HashMap;
use std::time::Duration;
use tokio::time::Instant;
use wayland_client::protocol::wl_output::WlOutput;

use super::media::{self, Media};
use super::notices::{self, Group};
use super::power;
use super::widgets::{Fill, Ground, Key, Pages, Picture, Plate, Shake, typed_text};
use super::{App, Message as AppMessage, State};
use crate::{common, fl};

/// The unlock page closes after this long without input.
const IDLE: Duration = Duration::from_secs(30);
/// More dots than this do not fit in portrait.
const MAX_DOTS: usize = 20;
/// Smallest size of anything that can be tapped.
const TARGET: f32 = 56.0;
/// Widest that the cards on the resting page get.
const CARDS: f32 = 600.0;
/// Height of the media card, and of its cover.
const MEDIA: f32 = 96.0;
const ART: f32 = 76.0;
/// Height of an application with notifications, and of the line that counts the rest.
const ROW: f32 = 52.0;
const MORE: f32 = 32.0;
/// More applications than this are only counted.
const MAX_ROWS: usize = 4;
const GAP: f32 = 12.0;
/// Above and below the rows.
const EDGE: f32 = 4.0;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Entry {
    #[default]
    NumberPad,
    Password,
}

#[derive(Clone, Debug)]
pub enum Message {
    Open,
    Close,
    /// The screen was touched.
    Touch,
    /// The idle timer ran out.
    Idle,
    /// Draw again, see [`present`].
    Present,
    Digit(char),
    Delete,
    Confirm,
    Entry(Entry),
    ToggleReveal,
    /// Another player matters now, or it changed.
    Media(Option<Media>),
    /// A button of the media card was tapped.
    Control(media::Command),
    Notices(Vec<Group>),
    /// The screen came on or went off.
    Power(bool),
}

/// What the resting page follows while the program runs. Nothing is sent unless it changed.
pub fn subscriptions() -> [Subscription<AppMessage>; 3] {
    [
        media::subscription().map(|media| AppMessage::Tablet(Message::Media(media))),
        notices::subscription().map(|groups| AppMessage::Tablet(Message::Notices(groups))),
        power::subscription().map(|on| AppMessage::Tablet(Message::Power(on))),
    ]
}

/// State of the tablet lock screen.
pub struct Tablet {
    pub enabled: bool,
    /// The unlock page is shown instead of the resting page.
    open: bool,
    entry: Entry,
    /// Show the password as text.
    reveal: bool,
    /// A secret was submitted and PAM has not asked for another one yet.
    waiting: bool,
    /// Information from PAM about this attempt, such as a lockout time.
    notice: Option<String>,
    /// Number of failed attempts, which triggers the shake.
    failures: u32,
    last_input: Instant,
    idle_timer: bool,
    /// The on-screen keyboard was open before the lock.
    keyboard_was_open: bool,
    subsurfaces: HashMap<WlOutput, SurfaceId>,
    screen_off: bool,
    /// Outputs that turned while the screen was off.
    turned: Vec<WlOutput>,
    /// This program took over a session that was locked already.
    pub recovered: bool,
    media: Option<Media>,
    notices: Vec<Group>,
}

impl Tablet {
    pub fn new() -> Self {
        Self {
            enabled: enabled_in_config(),
            open: false,
            entry: Entry::default(),
            reveal: false,
            waiting: false,
            notice: None,
            failures: 0,
            last_input: Instant::now(),
            idle_timer: false,
            keyboard_was_open: false,
            subsurfaces: HashMap::new(),
            screen_off: false,
            turned: Vec::new(),
            recovered: false,
            media: None,
            notices: Vec::new(),
        }
    }

    /// The session is locked now. Start on the resting page with no on-screen
    /// keyboard, also if an earlier locker crashed and left it open.
    pub fn locked(&mut self) -> Task<AppMessage> {
        if !self.enabled {
            return Task::none();
        }
        self.open = false;
        self.entry = Entry::default();
        self.reveal = false;
        self.waiting = false;
        self.notice = None;
        self.keyboard_was_open = set_on_screen_keyboard(false);
        // A locker that crashed and came back has not locked anything. What plays then was started on the lock screen.
        if std::mem::take(&mut self.recovered) {
            return present();
        }
        let pause = cosmic::task::future(async {
            media::pause_videos().await;
            AppMessage::None
        });
        Task::batch([present(), pause])
    }

    pub fn unlocked(&mut self) {
        if !self.enabled {
            return;
        }
        set_on_screen_keyboard(std::mem::take(&mut self.keyboard_was_open));
        // The compositor destroys subsurfaces with their lock surface.
        self.subsurfaces.clear();
    }

    /// Remember the subsurface that shows the content on `output`.
    pub fn set_subsurface(&mut self, output: WlOutput, id: SurfaceId) {
        self.subsurfaces.insert(output, id);
    }

    pub fn forget_output(&mut self, output: &WlOutput) {
        self.subsurfaces.remove(output);
    }
}

/// Draw a new subsurface once more after it got its first buffer.
///
/// A synchronized subsurface shows a buffer only after its parent is committed
/// again. Without a redraw it would stay invisible until the next input.
fn present() -> Task<AppMessage> {
    Task::batch([30, 120, 500].map(|ms| {
        cosmic::task::future(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            AppMessage::Tablet(Message::Present)
        })
    }))
}

fn enabled_in_config() -> bool {
    cosmic_greeter_config::Config::load().0.tablet_mode
}

/// Show or hide the on-screen keyboard. Returns whether that changed anything.
fn set_on_screen_keyboard(show: bool) -> bool {
    use cosmic_config::CosmicConfigEntry;
    use cosmic_osk_config::Config;
    let handler = match Config::handler() {
        Ok(handler) => handler,
        Err(err) => {
            tracing::error!("failed to create OSK config handler: {}", err);
            return false;
        }
    };
    let mut config = Config::get_entry(&handler).unwrap_or_else(|(_, config)| config);
    if config.always_shown == show {
        return false;
    }
    match config.set_always_shown(&handler, show) {
        Ok(changed) => changed,
        Err(err) => {
            tracing::error!("failed to set OSK always_shown config: {}", err);
            false
        }
    }
}

/// Position and size of a subsurface that covers an output of this size.
pub fn full_size((width, height): (u32, u32)) -> (Point, Size) {
    (Point::ORIGIN, Size::new(width as f32, height as f32))
}

/// Split a localized time into the clock and its day period, if it has one.
fn split_day_period(time: &str) -> (String, String) {
    let is_clock = |part: &&str| part.chars().any(char::is_numeric);
    let parts: Vec<&str> = time.split_whitespace().collect();
    let clock = parts.iter().copied().filter(is_clock).collect::<Vec<_>>();
    let period = parts.iter().copied().filter(|part| !is_clock(part));
    (clock.join(" "), period.collect::<Vec<_>>().join(" "))
}

/// How many rows fit into `room`, and whether a line for the others follows them.
fn fit_rows(count: usize, room: f32) -> (usize, bool) {
    (0..=count.min(MAX_ROWS))
        .rev()
        .map(|rows| (rows, rows < count))
        .find(|(rows, more)| *rows as f32 * ROW + if *more { MORE } else { 0.0 } <= room)
        .unwrap_or((0, false))
}

impl App {
    fn prompt_value(&self) -> Option<&str> {
        self.common
            .prompt_opt
            .as_ref()
            .and_then(|(_, _, value)| value.as_deref())
    }

    /// PAM asks for a secret and has no answer yet.
    fn can_type(&self) -> bool {
        !self.authenticating && !self.tablet.waiting && self.prompt_value().is_some()
    }

    /// Change what was typed so far.
    fn edit(&mut self, change: impl FnOnce(&mut String)) {
        if !self.can_type() {
            return;
        }
        self.phone_unlock_attempt = None;
        if let Some((_, _, Some(value))) = &mut self.common.prompt_opt {
            change(value);
        }
    }

    fn focus_input(&self) -> Task<AppMessage> {
        if !self.tablet.open || self.tablet.entry != Entry::Password {
            return Task::none();
        }
        self.common
            .active_surface_id_opt
            .and_then(|id| self.common.surface_names.get(&id))
            .and_then(|name| self.common.text_input_ids.get(name))
            .map_or_else(Task::none, |id| widget::text_input::focus(id.clone()))
    }

    fn set_entry(&mut self, entry: Entry) -> Task<AppMessage> {
        self.tablet.entry = entry;
        self.tablet.reveal = false;
        self.focus_input()
    }

    fn close_page(&mut self) {
        self.tablet.open = false;
        self.tablet.reveal = false;
        self.edit(String::clear);
        self.common.error_opt = None;
        self.tablet.notice = None;
        set_on_screen_keyboard(false);
    }

    fn open_page(&mut self) -> Task<AppMessage> {
        if !self.tablet.open {
            self.tablet.open = true;
            self.tablet.entry = Entry::NumberPad;
        }
        self.input_happened()
    }

    /// Restart the idle time. One sleeping task covers any amount of input.
    fn input_happened(&mut self) -> Task<AppMessage> {
        self.tablet.last_input = Instant::now();
        if !self.tablet.open || self.tablet.idle_timer {
            return Task::none();
        }
        self.idle_timer(IDLE)
    }

    fn idle_timer(&mut self, wait: Duration) -> Task<AppMessage> {
        self.tablet.idle_timer = true;
        cosmic::task::future(async move {
            tokio::time::sleep(wait).await;
            AppMessage::Tablet(Message::Idle)
        })
    }

    pub(super) fn update_tablet(&mut self, message: Message) -> Task<AppMessage> {
        // These come at any time, so that the page is complete when the session is locked.
        let message = match message {
            Message::Media(media) => {
                self.tablet.media = media;
                return Task::none();
            }
            Message::Notices(groups) => {
                self.tablet.notices = groups;
                return Task::none();
            }
            Message::Power(on) => {
                self.tablet.screen_off = !on;
                return if on { self.screen_on() } else { Task::none() };
            }
            message => message,
        };
        if !self.tablet.enabled || !matches!(self.state, State::Locked { .. }) {
            self.tablet.idle_timer = false;
            return Task::none();
        }
        match message {
            Message::Open => return self.open_page(),
            Message::Close => self.close_page(),
            Message::Touch => return self.input_happened(),
            Message::Idle => {
                self.tablet.idle_timer = false;
                if !self.tablet.open {
                    return Task::none();
                }
                let left = IDLE.saturating_sub(self.tablet.last_input.elapsed());
                if !left.is_zero() {
                    return self.idle_timer(left);
                }
                if self.authenticating || self.phone_unlock_attempt.is_some() {
                    return self.idle_timer(IDLE);
                }
                self.close_page();
            }
            Message::Present | Message::Media(_) | Message::Notices(_) | Message::Power(_) => {}
            Message::Control(command) => {
                if let Some(media) = self.tablet.media.clone() {
                    return cosmic::task::future(async move {
                        media::control(media, command).await;
                        AppMessage::None
                    });
                }
            }
            Message::Digit(digit) => self.edit(|value| value.push(digit)),
            Message::Delete => self.edit(|value| {
                value.pop();
            }),
            Message::Confirm => return self.confirm(),
            Message::Entry(entry) => {
                self.edit(String::clear);
                self.common.error_opt = None;
                set_on_screen_keyboard(entry == Entry::Password);
                return self.set_entry(entry);
            }
            Message::ToggleReveal => {
                self.tablet.reveal = !self.tablet.reveal;
                return self.focus_input();
            }
        }
        Task::none()
    }

    fn confirm(&mut self) -> Task<AppMessage> {
        if !self.can_type() {
            return Task::none();
        }
        let value = self.prompt_value().unwrap_or_default().to_string();
        self.update(AppMessage::Submit(value))
    }

    /// See a message before the rest of the locker does. Returns the message
    /// unless it was handled here.
    pub(super) fn intercept(
        &mut self,
        message: AppMessage,
    ) -> Result<AppMessage, Task<AppMessage>> {
        if !self.tablet.enabled {
            return Ok(message);
        }
        match &message {
            AppMessage::Tablet(message) => return Err(self.update_tablet(message.clone())),
            // Going to sleep locks again. Wake up on the resting page.
            AppMessage::Lock if matches!(self.state, State::Locked { .. }) => self.close_page(),
            AppMessage::Submit(value) => {
                if !self.can_type() || value.is_empty() {
                    return Err(Task::none());
                }
                self.tablet.waiting = true;
                self.tablet.notice = None;
            }
            AppMessage::PasswordInput(..) => {
                if !self.can_type() {
                    return Err(Task::none());
                }
                self.tablet.last_input = Instant::now();
            }
            AppMessage::Error(_) => {
                if self.tablet.waiting {
                    self.tablet.failures = self.tablet.failures.wrapping_add(1);
                }
                self.authenticating = false;
                if let Some((_, _, Some(value))) = &mut self.common.prompt_opt {
                    value.clear();
                }
                // The time that PAM took to answer is not idle time.
                self.tablet.last_input = Instant::now();
            }
            AppMessage::Common(common::Message::Prompt(text, _, None)) => {
                // Keep the text beside the error that follows it.
                self.tablet.notice = Some(text.trim().to_string());
            }
            AppMessage::Common(common::Message::Prompt(_, _, Some(_))) => {
                // The field was read-only and lost the focus. It gets it back
                // with the first prompt.
                if std::mem::take(&mut self.tablet.waiting) {
                    self.common.prompt_opt = None;
                }
            }
            AppMessage::Common(common::Message::Key(modifiers, key, text)) => {
                return Err(self.key_pressed(*modifiers, key, text.as_deref()));
            }
            // There is no blurred panel. The new surface needs the focus.
            AppMessage::Common(common::Message::SubsurfaceOpened(_)) => {
                return Err(self.focus_input());
            }
            _ => {}
        }
        Ok(message)
    }

    /// A key of a connected keyboard that no text field took.
    fn key_pressed(
        &mut self,
        modifiers: Modifiers,
        key: &KeyboardKey,
        text: Option<&str>,
    ) -> Task<AppMessage> {
        if !matches!(self.state, State::Locked { .. }) {
            return Task::none();
        }
        let was_open = self.tablet.open;
        match key {
            KeyboardKey::Named(Named::Escape) => {
                self.close_page();
                return Task::none();
            }
            KeyboardKey::Named(Named::Enter) if was_open => {
                let activity = self.input_happened();
                return Task::batch([activity, self.confirm()]);
            }
            KeyboardKey::Named(Named::Backspace) if was_open => {
                self.edit(|value| {
                    value.pop();
                });
                return self.input_happened();
            }
            // These only wake the resting page.
            KeyboardKey::Named(Named::Enter | Named::Backspace) => return self.open_page(),
            _ if !was_open && text == Some(" ") => return self.open_page(),
            _ => {}
        }
        let Some(text) = typed_text(modifiers, text) else {
            return Task::none();
        };
        let mut tasks = vec![self.open_page()];
        self.edit(|value| value.push_str(text));
        // Letters can only come from a password. Show the field for them, but
        // no on-screen keyboard because there is a real one.
        if self.tablet.entry == Entry::NumberPad && !text.chars().all(|c| c.is_ascii_digit()) {
            tasks.push(self.set_entry(Entry::Password));
        } else {
            tasks.push(self.focus_input());
        }
        Task::batch(tasks)
    }

    /// Show the page again. A subsurface that was made while the screen was off never got its first
    /// frame, and would stay invisible until somebody touches it.
    fn screen_on(&mut self) -> Task<AppMessage> {
        let turned = std::mem::take(&mut self.tablet.turned);
        if !self.tablet.enabled || !matches!(self.state, State::Locked { .. }) {
            return Task::none();
        }
        tracing::info!("screen on, {} outputs turned while it was off", turned.len());
        Task::batch(turned.iter().map(|output| self.resize_subsurface(output)).chain([present()]))
    }

    /// Replace the subsurface of an output that changed its size, for example
    /// in a rotation. The lock surface below it is transparent and keeps the
    /// size that the compositor gave it, because it can only be created once.
    pub(super) fn resize_subsurface(&mut self, output: &WlOutput) -> Task<AppMessage> {
        if self.tablet.screen_off && !self.tablet.turned.contains(output) {
            self.tablet.turned.push(output.clone());
        }
        let Some(old) = self.tablet.subsurfaces.get(output).copied() else {
            return Task::none();
        };
        let (Some(&parent), Some(&rect), Some(name)) = (
            self.common.surface_ids.get(output),
            self.common.subsurface_rects.get(output),
            self.common.output_names.get(output).cloned(),
        ) else {
            return Task::none();
        };

        let id = SurfaceId::unique();
        self.tablet.set_subsurface(output.clone(), id);
        self.common.subsurface_outputs.remove(&old);
        self.common.subsurface_outputs.insert(id, output.clone());
        self.common.surface_names.remove(&old);
        self.common.surface_names.insert(id, name);
        self.common.active_surface_id_opt = Some(id);

        let create = surface::action::subsurface(
            move |_: &mut App| SctkSubsurfaceSettings {
                parent,
                id,
                loc: rect.position(),
                size: Some(rect.size()),
                z: 10,
                steal_keyboard_focus: true,
                gravity: Gravity::BottomRight,
                offset: (0, 0),
                input_zone: None,
            },
            Some(Box::new(move |app: &App| {
                app.menu(id).map(cosmic::Action::App)
            })),
        );
        cosmic::task::message(cosmic::Action::Surface(
            surface::action::destroy_subsurface(old),
        ))
        .chain(cosmic::task::message(cosmic::Action::Surface(create)))
        .chain(present())
    }

    pub(super) fn tablet_view(&self, surface_id: SurfaceId) -> Element<'_, AppMessage> {
        let size = self
            .common
            .subsurface_outputs
            .get(&surface_id)
            .and_then(|output| self.common.subsurface_rects.get(output))
            .map_or(Size::new(1280.0, 800.0), Rectangle::size);
        let unlock = match self.tablet.entry {
            Entry::NumberPad => self.number_pad_page(size),
            Entry::Password => self.password_page(size, surface_id),
        };
        Pages::new(
            self.resting_page(size),
            unlock,
            self.status_bar(),
            self.tablet.open,
            AppMessage::Tablet(Message::Open),
            AppMessage::Tablet(Message::Close),
            AppMessage::Tablet(Message::Touch),
        )
        .into()
    }

    /// Network and battery in the top right corner.
    fn status_bar(&self) -> Element<'_, AppMessage> {
        let mut row = widget::row::with_capacity(4)
            .spacing(12)
            .padding([0, 28])
            .align_y(Alignment::Center)
            .push(widget::space::horizontal().width(Length::Fill));
        if let Some(icon) = &self.common.network_icon_opt {
            row = row.push(icon.clone().size(22));
        }
        if let Some((icon, percent)) = &self.common.power_info_opt {
            let mut text = format!("{percent:.0}%");
            if self.common.charging {
                text = format!("{text}, {}", fl!("tablet-charging"));
            }
            row = row
                .push(icon.clone().size(22))
                .push(widget::text::title4(text));
        }
        row.height(Length::Fixed(TARGET)).into()
    }

    /// Time in the top left corner of the unlock page.
    fn small_clock(&self) -> Element<'_, AppMessage> {
        let military_time = self.flags.user_data.time_applet_config.military_time;
        widget::container(widget::text::title4(
            self.common.time.format_time(military_time),
        ))
        .padding([0, 28])
        .width(Length::Fill)
        .center_y(Length::Fixed(TARGET))
        .into()
    }

    fn resting_page(&self, size: Size) -> Element<'_, AppMessage> {
        let military_time = self.flags.user_data.time_applet_config.military_time;
        let (clock, period) = split_day_period(&self.common.time.format_time(military_time));
        let mut time = widget::row::with_capacity(2)
            .spacing(12)
            .align_y(Alignment::End)
            .push(
                widget::text(clock)
                    .size(148)
                    .line_height(1.05)
                    .font(cosmic::font::light()),
            );
        if !period.is_empty() {
            time = time.push(
                widget::container(widget::text(period).size(32).font(cosmic::font::light()))
                    .padding([0, 0, 26, 0]),
            );
        }

        let mut hints = widget::column::with_capacity(3)
            .spacing(12)
            .align_x(Alignment::Center);
        if let Some(hint) = &self.fingerprint_hint {
            hints = hints
                .push(widget::icon::from_name("auth-fingerprint-symbolic").size(32))
                .push(large(hint).center());
        }
        hints = hints.push(
            widget::column::with_capacity(2)
                .spacing(4)
                .align_x(Alignment::Center)
                .push(symbol("go-up-symbolic", 20.0))
                .push(widget::text::title4(fl!("tablet-swipe-up"))),
        );

        widget::column::with_capacity(6)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .push(widget::space::vertical().height(Length::Fixed(TARGET)))
            .push(widget::space::vertical().height(Length::Fixed(size.height * 0.09)))
            .push(widget::text::title2(self.common.time.format_date()))
            .push(time)
            .push(widget::responsive(|room| self.cards(room)))
            .push(widget::container(hints).padding([0, 32, 32, 32]))
            .into()
    }

    /// What plays and who wrote, in the `room` between the clock and the hint.
    fn cards(&self, room: Size) -> Element<'_, AppMessage> {
        // Keeps clear of the clock and the hint.
        let mut left = room.height - 2.0 * GAP;
        let mut cards = widget::column::with_capacity(2).spacing(GAP);
        if let Some(media) = self.tablet.media.as_ref().filter(|_| left >= MEDIA) {
            cards = cards.push(media_card(media));
            left -= MEDIA + GAP;
        }
        let (rows, more) = fit_rows(self.tablet.notices.len(), left - 2.0 * EDGE);
        if rows > 0 || more {
            let mut list = widget::column::with_capacity(rows + 1);
            for group in &self.tablet.notices[..rows] {
                list = list.push(notice_row(group));
            }
            if more {
                let count = self.tablet.notices.len() - rows;
                let text = fl!("tablet-more-notifications", count = count);
                let text = widget::container(widget::text(text).size(16))
                    .padding([0, 0, 0, 64])
                    .center_y(Length::Fixed(MORE));
                list = list.push(Plate::new(text).opacity(0.75));
            }
            let list = list.width(Length::Fill).padding([EDGE, 0.0]);
            cards = cards.push(Plate::new(list).ground(Ground::Card, 24.0));
        }
        // Leaves room for the longest list, so that nothing moves when one arrives.
        let longest = MEDIA + MAX_ROWS as f32 * ROW + MORE + 2.0 * EDGE + 3.0 * GAP;
        let above = GAP + ((room.height - longest) / 2.0).clamp(0.0, 36.0);
        let width = (room.width - 64.0).clamp(0.0, CARDS);
        widget::container(cards.width(Length::Fixed(width)))
            .padding([above, 0.0, 0.0, 0.0])
            .center_x(Length::Fill)
            .into()
    }

    /// Name of the user, and their picture where there is room for it.
    fn user(&self) -> Element<'_, AppMessage> {
        let mut column = widget::column::with_capacity(2)
            .spacing(8)
            .align_x(Alignment::Center);
        if let Some(icon) = &self.flags.user_icon {
            column = column.push(
                widget::image(icon)
                    .width(Length::Fixed(64.0))
                    .height(Length::Fixed(64.0))
                    .border_radius([32.0; 4])
                    .content_fit(cosmic::iced::ContentFit::Cover),
            );
        }
        let user_data = &self.flags.user_data;
        let name = if user_data.full_name.is_empty() {
            &user_data.name
        } else {
            &user_data.full_name
        };
        column.push(widget::text::title3(name)).into()
    }

    /// One line of feedback. It has a fixed height, so nothing jumps.
    fn feedback(&self) -> Element<'_, AppMessage> {
        let content: Option<Element<'_, AppMessage>> = if self.authenticating {
            Some(large(fl!("authenticating")).into())
        } else if let Some(error) = &self.common.error_opt {
            let text = match &self.tablet.notice {
                Some(notice) if !notice.is_empty() => format!("{error} {notice}"),
                _ => error.clone(),
            };
            Some(
                widget::text::heading(text)
                    .size(18)
                    .center()
                    .class(theme::Text::Custom(|theme| {
                        cosmic::iced::widget::text::Style {
                            color: Some(theme.cosmic().destructive_text_color().into()),
                            ..Default::default()
                        }
                    }))
                    .into(),
            )
        } else if self.phone_unlock_attempt.is_some() {
            Some(large(fl!("phone-unlock-waiting")).center().into())
        } else if self.common.caps_lock && self.tablet.entry == Entry::Password {
            Some(large(fl!("caps-lock")).into())
        } else {
            self.tablet
                .notice
                .as_ref()
                .or(self.fingerprint_hint.as_ref())
                .map(|text| large(text).center().into())
        };
        widget::container(content.unwrap_or_else(|| widget::text("").into()))
            .width(Length::Fill)
            .max_width(560)
            .center_x(Length::Fill)
            .center_y(Length::Fixed(48.0))
            .into()
    }

    /// Smaller actions below the pad or the field.
    fn actions<'a>(
        &self,
        first: impl IntoIterator<Item = Element<'a, AppMessage>>,
    ) -> Element<'a, AppMessage> {
        let mut row = widget::row::with_capacity(4)
            .spacing(12)
            .align_y(Alignment::Center);
        for action in first {
            row = row.push(action);
        }
        if self.phone_unlock_configured {
            let (label, message) = if self.phone_unlock_attempt.is_some() {
                (fl!("cancel"), Some(AppMessage::CancelPhoneUnlock))
            } else {
                (
                    fl!("phone-unlock"),
                    (!self.authenticating).then_some(AppMessage::StartPhoneUnlock),
                )
            };
            row = row.push(action(label, message));
        }
        row.into()
    }

    fn prompt_label(&self) -> String {
        self.common
            .prompt_opt
            .as_ref()
            .filter(|(_, _, value)| value.is_some())
            .map(|(prompt, _, _)| prompt.trim().trim_end_matches(':').to_string())
            .unwrap_or_default()
    }

    fn number_pad_page(&self, size: Size) -> Element<'_, AppMessage> {
        let portrait = size.height > size.width;
        let (diameter, gap) = if portrait { (96.0, 20.0) } else { (84.0, 16.0) };
        let typed = self
            .prompt_value()
            .map_or(0, |value| value.chars().count())
            .min(MAX_DOTS);
        let can_type = self.can_type();

        let mut dots = widget::row::with_capacity(MAX_DOTS)
            .spacing(12)
            .height(Length::Fixed(16.0))
            .align_y(Alignment::Center);
        for _ in 0..typed {
            dots = dots.push(dot());
        }
        let entry: Element<'_, AppMessage> = if typed == 0 {
            widget::text::title4(self.prompt_label()).into()
        } else {
            dots.into()
        };
        let entry = widget::container(entry)
            .center_x(Length::Fill)
            .center_y(Length::Fixed(32.0));

        let key = |content: Element<'static, AppMessage>, fill, message: Message, enabled: bool| {
            Element::from(
                Key::new(content, diameter, diameter)
                    .fill(fill)
                    .on_press(enabled.then_some(AppMessage::Tablet(message))),
            )
        };
        let digit = |digit: char| {
            key(
                widget::text(digit.to_string()).size(34).into(),
                Fill::Normal,
                Message::Digit(digit),
                can_type,
            )
        };
        let can_submit = can_type && typed > 0;
        let icon = |name: &'static str| {
            let opacity = if can_submit { 1.0 } else { 0.45 };
            Element::from(
                widget::icon::from_name(name)
                    .size(28)
                    .icon()
                    .opacity(opacity),
            )
        };
        let row = |keys: [Element<'static, AppMessage>; 3]| {
            widget::row::with_children(Vec::from(keys)).spacing(gap)
        };
        let pad = widget::column::with_capacity(4)
            .spacing(gap)
            .push(row(['1', '2', '3'].map(digit)))
            .push(row(['4', '5', '6'].map(digit)))
            .push(row(['7', '8', '9'].map(digit)))
            .push(row([
                key(
                    icon("edit-clear-symbolic"),
                    Fill::None,
                    Message::Delete,
                    can_submit,
                ),
                digit('0'),
                key(
                    icon("go-next-symbolic"),
                    Fill::Accent,
                    Message::Confirm,
                    can_submit,
                ),
            ]));

        let password = action(
            fl!("tablet-use-password"),
            Some(AppMessage::Tablet(Message::Entry(Entry::Password))),
        );
        widget::column::with_capacity(9)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .push(self.small_clock())
            .push(widget::space::vertical().height(Length::FillPortion(2)))
            .push(self.user())
            .push(widget::space::vertical().height(Length::Fixed(gap)))
            .push(Shake::new(entry, self.tablet.failures))
            .push(self.feedback())
            .push(pad)
            .push(widget::space::vertical().height(Length::Fixed(gap)))
            .push(self.actions([password]))
            .push(widget::space::vertical().height(Length::FillPortion(3)))
            .into()
    }

    /// Everything stays in the upper half, clear of the on-screen keyboard.
    fn password_page(&self, size: Size, surface_id: SurfaceId) -> Element<'_, AppMessage> {
        let can_type = self.can_type();
        let value = self.prompt_value().unwrap_or_default();
        let can_submit = can_type && !value.is_empty();
        let secret = self
            .common
            .prompt_opt
            .as_ref()
            .is_none_or(|(_, secret, _)| *secret);
        let hidden = secret && !self.tablet.reveal;

        let id = self
            .common
            .surface_names
            .get(&surface_id)
            .and_then(|name| self.common.text_input_ids.get(name))
            .cloned()
            .unwrap_or_else(|| widget::Id::new("text_input"));
        let mut input = widget::text_input::text_input(self.prompt_label(), value)
            .id(id)
            .size(20)
            .padding([14, 20])
            .width(Length::Fill);
        if hidden {
            input = input.password();
        }
        if can_type {
            let prompt = self
                .common
                .prompt_opt
                .as_ref()
                .map(|(prompt, _, _)| prompt.clone())
                .unwrap_or_default();
            input = input
                .on_input(move |value| AppMessage::PasswordInput(prompt.clone(), secret, value))
                .on_submit(AppMessage::Submit);
        }
        let confirm = Key::new(
            widget::icon::from_name("go-next-symbolic")
                .size(24)
                .icon()
                .opacity(if can_submit { 1.0 } else { 0.45 }),
            TARGET,
            TARGET,
        )
        .fill(Fill::Accent)
        .on_press(can_submit.then_some(AppMessage::Tablet(Message::Confirm)));
        let field = widget::row::with_capacity(2)
            .spacing(12)
            .align_y(Alignment::Center)
            .push(input)
            .push(confirm)
            .width(Length::Fixed((size.width - 64.0).min(520.0)));

        let reveal = if self.tablet.reveal {
            fl!("tablet-hide-password")
        } else {
            fl!("tablet-show-password")
        };
        let mut actions = vec![action(
            fl!("tablet-use-number-pad"),
            Some(AppMessage::Tablet(Message::Entry(Entry::NumberPad))),
        )];
        if secret {
            actions.push(action(
                reveal,
                Some(AppMessage::Tablet(Message::ToggleReveal)),
            ));
        }
        actions.push(
            Key::new(
                widget::icon::from_name("input-keyboard-symbolic").size(24),
                TARGET,
                TARGET,
            )
            .on_press(Some(AppMessage::Common(common::Message::OnScreenKeyboard)))
            .into(),
        );

        widget::column::with_capacity(8)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .push(self.small_clock())
            .push(widget::space::vertical().height(Length::Fixed(size.height * 0.02)))
            .push(self.user())
            .push(widget::space::vertical().height(Length::Fixed(20.0)))
            .push(Shake::new(field, self.tablet.failures))
            .push(self.feedback())
            .push(self.actions(actions))
            .into()
    }
}

/// One line that ends in dots if it is too long.
fn line<'a>(text: &'a str, size: f32) -> widget::Text<'a, cosmic::Theme> {
    use cosmic::iced::core::text::{Ellipsize, EllipsizeHeightLimit, Wrapping};
    widget::text(text)
        .size(size)
        .width(Length::Fill)
        .wrapping(Wrapping::None)
        .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
}

fn symbol(name: &'static str, size: f32) -> Picture {
    Picture::icon(widget::icon::from_name(name).handle(), size)
}

/// A rounded square for something that has no picture.
fn tile<'a>(name: &'static str, side: f32) -> Element<'a, AppMessage> {
    let content = widget::container(symbol(name, (side * 0.5).round())).center(Length::Fixed(side));
    Plate::new(content).ground(Ground::Tint, side * 0.18).into()
}

fn media_card(media: &Media) -> Element<'_, AppMessage> {
    let cover = match &media.cover {
        Some(cover) => Picture::image(cover.clone(), ART, ART * 0.18).into(),
        None => tile("audio-x-generic-symbolic", ART),
    };
    let mut texts = widget::column::with_capacity(2)
        .spacing(4)
        .width(Length::Fill)
        .push(line(&media.title, 20.0).font(cosmic::font::semibold()));
    if !media.artist.is_empty() {
        texts = texts.push(Plate::new(line(&media.artist, 16.0)).opacity(0.75));
    }
    let play = if media.playing {
        "media-playback-pause-symbolic"
    } else {
        "media-playback-start-symbolic"
    };
    let buttons = [
        (
            "media-skip-backward-symbolic",
            media::Command::Previous,
            Fill::None,
            media.can_previous,
        ),
        (
            play,
            media::Command::PlayPause,
            Fill::Normal,
            media.can_toggle,
        ),
        (
            "media-skip-forward-symbolic",
            media::Command::Next,
            Fill::None,
            media.can_next,
        ),
    ];
    let mut row = widget::row::with_capacity(5)
        .height(Length::Fixed(MEDIA))
        .padding([0, 14, 0, 10])
        .align_y(Alignment::Center)
        .push(cover)
        .push(widget::space::horizontal().width(Length::Fixed(16.0)))
        .push(texts)
        .push(widget::space::horizontal().width(Length::Fixed(8.0)));
    for (name, command, fill, _) in buttons.into_iter().filter(|(.., usable)| *usable) {
        row = row.push(
            Key::new(symbol(name, 26.0), TARGET, TARGET)
                .fill(fill)
                .on_tap(AppMessage::Tablet(Message::Control(command))),
        );
    }
    Plate::new(row).ground(Ground::Card, 24.0).into()
}

/// Who wrote and how often, never what.
fn notice_row(group: &Group) -> Element<'_, AppMessage> {
    const ICON: f32 = 38.0;
    let icon = match &group.app.icon {
        Some(icon) => Picture::icon(icon.clone(), ICON).into(),
        None => tile("notification-symbolic", ICON),
    };
    let count = widget::text(group.count.to_string())
        .size(14)
        .font(cosmic::font::bold());
    let badge = widget::container(count)
        .padding([0, 8])
        .center_y(Length::Fixed(24.0));
    widget::row::with_capacity(3)
        .spacing(16)
        .height(Length::Fixed(ROW))
        .padding([0, 14, 0, 10])
        .align_y(Alignment::Center)
        .push(icon)
        .push(line(&group.app.name, 18.0))
        .push(Plate::new(badge).ground(Ground::Accent, 12.0))
        .into()
}

fn large<'a>(text: impl Into<std::borrow::Cow<'a, str>> + 'a) -> widget::Text<'a, cosmic::Theme> {
    widget::text::body(text).size(18)
}

fn dot<'a>() -> Element<'a, AppMessage> {
    widget::container(widget::space::horizontal().width(Length::Fixed(14.0)))
        .width(Length::Fixed(14.0))
        .height(Length::Fixed(14.0))
        .class(theme::Container::custom(|theme| widget::container::Style {
            background: Some(cosmic::iced::Background::Color(
                theme.cosmic().on_bg_color().into(),
            )),
            border: cosmic::iced::Border::default().rounded(7.0),
            ..Default::default()
        }))
        .into()
}

fn action<'a>(label: String, message: Option<AppMessage>) -> Element<'a, AppMessage> {
    Key::pill(widget::text::heading(label).size(16), TARGET)
        .on_press(message)
        .into()
}

#[cfg(test)]
mod tests {
    use super::{MORE, ROW, fit_rows, split_day_period};

    #[test]
    fn rows_fit_into_the_room() {
        assert_eq!(fit_rows(0, 500.0), (0, false));
        assert_eq!(fit_rows(4, 500.0), (4, false));
        assert_eq!(fit_rows(9, 500.0), (4, true));
        assert_eq!(fit_rows(3, 2.0 * ROW + MORE), (2, true));
        assert_eq!(fit_rows(3, 2.0 * ROW + MORE - 1.0), (1, true));
        assert_eq!(fit_rows(3, MORE), (0, true));
        assert_eq!(fit_rows(3, -20.0), (0, false));
    }

    #[test]
    fn day_period_is_split_off() {
        let split = |time| {
            let (clock, period) = split_day_period(time);
            format!("{clock}|{period}")
        };
        assert_eq!(split("9:41\u{202f}PM"), "9:41|PM");
        assert_eq!(split("9:41 PM"), "9:41|PM");
        assert_eq!(split("21:41"), "21:41|");
        assert_eq!(split("오후 9:41"), "9:41|오후");
    }
}

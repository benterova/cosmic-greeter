// SPDX-License-Identifier: GPL-3.0-only

//! Touch widgets of the tablet lock screen.
//!
//! They keep their own animation state and only change how finished layouts
//! are drawn, so a frame of motion neither sends a message nor lays anything
//! out. A redraw is requested only while something moves.

use cosmic::iced::core::{
    Background, Border, Clipboard, Color, Event, Layout, Length, Point, Rectangle, Renderer as _,
    Shell, Size, Vector, Widget, image, keyboard, layout, mouse, overlay, renderer, svg, touch,
    widget::{Operation, Tree, tree},
    window,
};
use cosmic::widget::icon;
use cosmic::{Element, Renderer, Theme};
use std::time::{Duration, Instant};

/// Movement below this is a tap.
const SLOP: f32 = 12.0;
/// Part of the height that a finger travels between the two pages.
const TRAVEL: f32 = 0.3;
/// Speed in pixels per millisecond above which a release continues the swipe.
const FLICK: f32 = 0.4;
/// How far the unlock page rises while it fades in.
const RISE: f32 = 48.0;
/// Opacity of the tint that keeps text readable on any wallpaper.
const TINT: f32 = 0.5;
/// Shortest time a key stays highlighted.
const HIGHLIGHT: Duration = Duration::from_millis(120);
const SHAKE: Duration = Duration::from_millis(360);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Input {
    Down(Option<touch::Finger>, Point),
    Move(Option<touch::Finger>, Point),
    Up(Option<touch::Finger>),
    Lost(Option<touch::Finger>),
}

/// Treat the first mouse button like a finger.
fn classify(event: &Event, cursor: mouse::Cursor) -> Option<Input> {
    use mouse::{Button::Left, Event as Mouse};
    use touch::Event as Touch;
    match event {
        Event::Touch(Touch::FingerPressed { id, position }) => {
            Some(Input::Down(Some(*id), *position))
        }
        Event::Touch(Touch::FingerMoved { id, position }) => {
            Some(Input::Move(Some(*id), *position))
        }
        Event::Touch(Touch::FingerLifted { id, .. }) => Some(Input::Up(Some(*id))),
        Event::Touch(Touch::FingerLost { id, .. }) => Some(Input::Lost(Some(*id))),
        Event::Mouse(Mouse::ButtonPressed(Left)) => cursor
            .position()
            .map(|position| Input::Down(None, position)),
        Event::Mouse(Mouse::CursorMoved { position }) => Some(Input::Move(None, *position)),
        Event::Mouse(Mouse::ButtonReleased(Left)) => Some(Input::Up(None)),
        Event::Mouse(Mouse::CursorLeft) => Some(Input::Lost(None)),
        _ => None,
    }
}

fn faded(style: &renderer::Style, alpha: f32) -> renderer::Style {
    renderer::Style {
        icon_color: style.icon_color.scale_alpha(alpha),
        text_color: style.text_color.scale_alpha(alpha),
        scale_factor: style.scale_factor,
    }
}

/// Cut the tint into tiles of whole pixels.
///
/// The software renderer blends a quad through a mask if it is larger than the
/// part of the screen that changed. That is many times slower than a plain
/// fill, and one quad behind everything is always larger. Most tiles are not.
fn tiles(area: Rectangle, scale: f32) -> impl Iterator<Item = Rectangle> {
    const PIXELS: f32 = 160.0;
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let size = PIXELS / scale;
    let columns = (area.width / size).ceil() as usize;
    let rows = (area.height / size).ceil() as usize;
    (0..rows)
        .flat_map(move |row| (0..columns).map(move |column| (column, row)))
        .filter_map(move |(column, row)| {
            Rectangle::new(
                Point::new(area.x + column as f32 * size, area.y + row as f32 * size),
                Size::new(size, size),
            )
            .intersection(&area)
        })
}

/// Position between the resting page (0) and the unlock page (1).
#[derive(Debug)]
struct Slide {
    progress: f32,
    target: f32,
    last_frame: Option<Instant>,
    drag: Option<Drag>,
}

#[derive(Debug)]
struct Drag {
    finger: Option<touch::Finger>,
    start: Point,
    from: f32,
    last: (Point, Instant),
    /// Upward speed in pixels per millisecond.
    speed: f32,
    moved: bool,
}

/// How a touch on the background ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Release {
    Tap,
    Open,
    Close,
}

impl Slide {
    fn new(open: bool) -> Self {
        let progress = if open { 1.0 } else { 0.0 };
        Self {
            progress,
            target: progress,
            last_frame: None,
            drag: None,
        }
    }

    fn press(&mut self, finger: Option<touch::Finger>, position: Point, now: Instant) {
        if self.drag.is_none() {
            self.drag = Some(Drag {
                finger,
                start: position,
                from: self.progress,
                last: (position, now),
                speed: 0.0,
                moved: false,
            });
        }
    }

    /// Follow the finger. Returns whether the pages moved.
    fn drag(
        &mut self,
        finger: Option<touch::Finger>,
        position: Point,
        now: Instant,
        height: f32,
    ) -> bool {
        let Some(drag) = self.drag.as_mut().filter(|drag| drag.finger == finger) else {
            return false;
        };
        let elapsed = now.duration_since(drag.last.1).as_secs_f32() * 1000.0;
        if elapsed > 0.0 {
            let speed = (drag.last.0.y - position.y) / elapsed;
            drag.speed = drag.speed * 0.4 + speed * 0.6;
            drag.last = (position, now);
        }
        drag.moved |= position.distance(drag.start) > SLOP;
        if !drag.moved {
            return false;
        }
        let up = drag.start.y - position.y;
        self.progress = (drag.from + up / (height * TRAVEL).max(1.0)).clamp(0.0, 1.0);
        true
    }

    fn release(&mut self, finger: Option<touch::Finger>, now: Instant) -> Option<Release> {
        self.drag.as_ref().filter(|drag| drag.finger == finger)?;
        let drag = self.drag.take()?;
        self.last_frame = None;
        if !drag.moved {
            return Some(Release::Tap);
        }
        // A finger that rested before it was lifted has no speed.
        let rested = now.duration_since(drag.last.1) > Duration::from_millis(80);
        let speed = if rested { 0.0 } else { drag.speed };
        Some(if speed > FLICK {
            Release::Open
        } else if speed < -FLICK {
            Release::Close
        } else if self.progress > 0.5 {
            Release::Open
        } else {
            Release::Close
        })
    }

    /// Advance the animation. Returns whether another frame is needed.
    fn step(&mut self, now: Instant) -> bool {
        if self.drag.as_ref().is_some_and(|drag| drag.moved) || self.progress == self.target {
            self.last_frame = None;
            return false;
        }
        // The first frame, or one after a stall, moves by one 60 Hz frame.
        let elapsed = self
            .last_frame
            .map_or(16.0, |last| now.duration_since(last).as_secs_f32() * 1000.0)
            .min(34.0);
        self.last_frame = Some(now);
        self.progress += (self.target - self.progress) * (1.0 - (-elapsed / 55.0).exp());
        if (self.target - self.progress).abs() < 0.004 {
            self.progress = self.target;
        }
        true
    }

    fn resting_alpha(&self) -> f32 {
        (1.0 - self.progress * 2.0).clamp(0.0, 1.0)
    }

    fn unlock_alpha(&self) -> f32 {
        (self.progress * 2.0 - 1.0).clamp(0.0, 1.0)
    }
}

/// The resting page and the unlock page on top of each other. A swipe moves
/// between them and a tap on the resting page opens the unlock page, unless
/// something on the page keeps the tap. The status stays in place on both.
pub struct Pages<'a, Message> {
    children: [Element<'a, Message>; 3],
    open: bool,
    on_open: Message,
    on_close: Message,
    on_touch: Message,
}

impl<'a, Message: Clone + 'a> Pages<'a, Message> {
    pub fn new(
        resting: impl Into<Element<'a, Message>>,
        unlock: impl Into<Element<'a, Message>>,
        status: impl Into<Element<'a, Message>>,
        open: bool,
        on_open: Message,
        on_close: Message,
        on_touch: Message,
    ) -> Self {
        Self {
            children: [resting.into(), unlock.into(), status.into()],
            open,
            on_open,
            on_close,
            on_touch,
        }
    }
}

impl<Message: Clone> Widget<Message, Theme, Renderer> for Pages<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Slide>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(Slide::new(self.open))
    }

    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.state.downcast_mut::<Slide>().target = if self.open { 1.0 } else { 0.0 };
        tree.diff_children(&mut self.children);
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let limits = limits.width(Length::Fill).height(Length::Fill);
        let nodes = self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .map(|(child, tree)| child.as_widget_mut().layout(tree, renderer, &limits))
            .collect();
        layout::Node::with_children(limits.max(), nodes)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if let Some(layout) = layout.children().nth(1) {
            self.children[1].as_widget_mut().operate(
                &mut tree.children[1],
                layout,
                renderer,
                operation,
            );
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let slide = tree.state.downcast_mut::<Slide>();
        let input = classify(event, cursor);

        if matches!(input, Some(Input::Down(..))) {
            shell.publish(self.on_touch.clone());
        }

        // The unlock page gets input once it is mostly there. While a finger
        // moves the pages, it gets nothing.
        let dragging = slide.drag.is_some();
        let keyboard = matches!(event, Event::Keyboard(_) | Event::InputMethod(_));
        if (self.open && (slide.progress > 0.6 || keyboard) && !dragging)
            || matches!(event, Event::Window(_))
            || matches!(input, Some(Input::Up(_) | Input::Lost(_)))
        {
            if let Some(layout) = layout.children().nth(1) {
                self.children[1].as_widget_mut().update(
                    &mut tree.children[1],
                    event,
                    layout,
                    cursor,
                    renderer,
                    clipboard,
                    shell,
                    viewport,
                );
            }
        }

        // The resting page takes taps while it is at rest. It never keeps a
        // press, so a swipe can start anywhere, and it always sees how one ends.
        let captured = shell.is_event_captured();
        let at_rest = !self.open && slide.progress < 0.05;
        if matches!(event, Event::Window(_))
            || match input {
                Some(Input::Down(..)) => at_rest,
                Some(_) => true,
                None => false,
            }
        {
            if let Some(layout) = layout.children().next() {
                self.children[0].as_widget_mut().update(
                    &mut tree.children[0],
                    event,
                    layout,
                    cursor,
                    renderer,
                    clipboard,
                    shell,
                    viewport,
                );
            }
        }
        let tap_kept = !captured && shell.is_event_captured();

        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            if slide.step(*now) {
                shell.request_redraw();
            }
            return;
        }

        let now = Instant::now();
        match input {
            Some(Input::Down(finger, position)) => {
                if !shell.is_event_captured() {
                    slide.press(finger, position, now);
                }
            }
            Some(Input::Move(finger, position)) => {
                if slide.drag(finger, position, now, layout.bounds().height) {
                    shell.request_redraw();
                }
            }
            Some(Input::Up(finger)) => {
                if let Some(release) = slide.release(finger, now) {
                    match release {
                        Release::Tap if self.open || tap_kept => {}
                        Release::Tap | Release::Open => shell.publish(self.on_open.clone()),
                        Release::Close => shell.publish(self.on_close.clone()),
                    }
                    shell.request_redraw();
                }
            }
            Some(Input::Lost(finger)) => {
                if slide.release(finger, now).is_some() {
                    shell.request_redraw();
                }
            }
            None => {}
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        match layout.children().nth(1) {
            Some(layout) if self.open => self.children[1].as_widget().mouse_interaction(
                &tree.children[1],
                layout,
                cursor,
                viewport,
                renderer,
            ),
            _ => mouse::Interaction::default(),
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let slide = tree.state.downcast_ref::<Slide>();
        let bounds = layout.bounds();
        let tint: Color = theme.cosmic().background(false).base.into();
        for bounds in tiles(bounds, style.scale_factor as f32) {
            renderer.fill_quad(
                renderer::Quad {
                    bounds,
                    ..renderer::Quad::default()
                },
                Background::Color(Color { a: TINT, ..tint }),
            );
        }

        let on: Color = theme.cosmic().on_bg_color().into();
        let style = renderer::Style {
            icon_color: on,
            text_color: on,
            scale_factor: style.scale_factor,
        };
        let pages = [
            (
                slide.resting_alpha(),
                -slide.progress * bounds.height * TRAVEL,
            ),
            (slide.unlock_alpha(), (1.0 - slide.progress) * RISE),
            (1.0, 0.0),
        ];
        for (((child, tree), layout), (alpha, dy)) in self
            .children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .zip(pages)
        {
            if alpha <= 0.0 {
                continue;
            }
            let style = faded(&style, alpha);
            let offset = Vector::new(0.0, dy);
            renderer.with_translation(offset, |renderer| {
                child.as_widget().draw(
                    tree,
                    renderer,
                    theme,
                    &style,
                    layout,
                    cursor,
                    &(*viewport - offset),
                );
            });
        }
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        if !self.open {
            return None;
        }
        self.children[1].as_widget_mut().overlay(
            &mut tree.children[1],
            layout.children().nth(1)?,
            renderer,
            viewport,
            translation,
        )
    }
}

impl<'a, Message: Clone + 'a> From<Pages<'a, Message>> for Element<'a, Message> {
    fn from(pages: Pages<'a, Message>) -> Self {
        Element::new(pages)
    }
}

/// How a [`Key`] is filled.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fill {
    /// Only a pressed key has a background.
    None,
    Normal,
    Accent,
}

/// A large round key that acts when it is touched, like the keys of a phone.
/// Several fingers can overlap without losing a key.
///
/// With [`Key::on_tap`] it acts when the finger lifts instead, and only if the
/// finger did not move, so a swipe can start on it.
pub struct Key<'a, Message> {
    content: Element<'a, Message>,
    size: Size<Length>,
    height: f32,
    fill: Fill,
    on_press: Option<Message>,
    on_tap: bool,
}

impl<'a, Message: Clone + 'a> Key<'a, Message> {
    pub fn new(content: impl Into<Element<'a, Message>>, width: f32, height: f32) -> Self {
        Self {
            content: content.into(),
            size: Size::new(Length::Fixed(width), Length::Fixed(height)),
            height,
            fill: Fill::Normal,
            on_press: None,
            on_tap: false,
        }
    }

    /// A key as wide as its content.
    pub fn pill(content: impl Into<Element<'a, Message>>, height: f32) -> Self {
        let mut key = Self::new(content, 0.0, height);
        key.size.width = Length::Shrink;
        key
    }

    pub fn fill(mut self, fill: Fill) -> Self {
        self.fill = fill;
        self
    }

    pub fn on_press(mut self, message: Option<Message>) -> Self {
        self.on_press = message;
        self
    }

    pub fn on_tap(mut self, message: Message) -> Self {
        self.on_press = Some(message);
        self.on_tap = true;
        self
    }
}

impl<Message: Clone> Key<'_, Message> {
    fn update_tap(
        &self,
        state: &mut KeyState,
        input: Option<Input>,
        bounds: Rectangle,
        shell: &mut Shell<'_, Message>,
    ) {
        match input {
            Some(Input::Down(finger, position))
                if state.finger.is_none() && bounds.contains(position) =>
            {
                state.finger = Some(finger);
                state.start = position;
                state.lit_until = Some(Instant::now() + HIGHLIGHT);
                shell.request_redraw();
            }
            Some(Input::Move(finger, position))
                if state.finger == Some(finger) && position.distance(state.start) > SLOP =>
            {
                state.finger = None;
                state.lit_until = None;
                shell.request_redraw();
            }
            Some(Input::Up(finger)) if state.finger == Some(finger) => {
                state.finger = None;
                // The layout may have changed below the finger.
                if bounds.contains(state.start)
                    && let Some(message) = &self.on_press
                {
                    shell.capture_event();
                    shell.publish(message.clone());
                }
                shell.request_redraw();
            }
            Some(Input::Lost(finger)) if state.finger == Some(finger) => {
                state.finger = None;
                shell.request_redraw();
            }
            _ => {}
        }
    }
}

#[derive(Debug, Default)]
struct KeyState {
    finger: Option<Option<touch::Finger>>,
    start: Point,
    lit_until: Option<Instant>,
}

impl KeyState {
    fn lit(&self) -> bool {
        self.finger.is_some() || self.lit_until.is_some()
    }
}

impl<Message: Clone> Widget<Message, Theme, Renderer> for Key<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<KeyState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(KeyState::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn size(&self) -> Size<Length> {
        self.size
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let content =
            self.content
                .as_widget_mut()
                .layout(&mut tree.children[0], renderer, &limits.loose());
        let width = match self.size.width {
            Length::Fixed(width) => width,
            _ => content.size().width + self.height,
        };
        let size = Size::new(width, self.height);
        let inner = content.size();
        layout::Node::with_children(
            size,
            vec![content.move_to(Point::new(
                (size.width - inner.width) / 2.0,
                (size.height - inner.height) / 2.0,
            ))],
        )
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<KeyState>();
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            if let Some(until) = state.lit_until {
                if *now >= until {
                    state.lit_until = None;
                    shell.request_redraw();
                } else {
                    shell.request_redraw_at(until);
                }
            }
            return;
        }
        if self.on_tap {
            self.update_tap(state, classify(event, cursor), layout.bounds(), shell);
            return;
        }
        match classify(event, cursor) {
            Some(Input::Down(finger, position)) if layout.bounds().contains(position) => {
                // A disabled key also keeps the touch, so it cannot start a swipe.
                shell.capture_event();
                if let Some(message) = &self.on_press {
                    shell.publish(message.clone());
                    state.finger = Some(finger);
                    state.lit_until = Some(Instant::now() + HIGHLIGHT);
                    shell.request_redraw();
                }
            }
            Some(Input::Up(finger) | Input::Lost(finger)) if state.finger == Some(finger) => {
                state.finger = None;
                shell.request_redraw();
            }
            _ => {}
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let lit = tree.state.downcast_ref::<KeyState>().lit();
        let cosmic = theme.cosmic();
        let component = match self.fill {
            Fill::Accent if self.on_press.is_some() => &cosmic.accent_button,
            _ => &cosmic.background(false).component,
        };
        let alpha = style.text_color.a;
        let base: Color = component.base.into();
        let on: Color = component.on.into();
        let accent = self.fill == Fill::Accent && self.on_press.is_some();
        // A trace of the label colour stands out from any wallpaper, in light
        // and dark themes.
        let (color, opacity) = match (accent, lit) {
            (true, false) => (base, 1.0),
            (true, true) => (component.pressed.into(), 1.0),
            (false, true) => (on, 0.45),
            (false, false) if self.fill == Fill::None => (on, 0.0),
            (false, false) => (on, 0.16),
        };
        let enabled = if self.on_press.is_some() || lit {
            1.0
        } else {
            0.45
        };
        let bounds = layout.bounds();
        if opacity > 0.0 {
            renderer.fill_quad(
                renderer::Quad {
                    bounds,
                    border: Border::default().rounded(bounds.height / 2.0),
                    ..renderer::Quad::default()
                },
                Background::Color(Color {
                    a: opacity * alpha * enabled,
                    ..color
                }),
            );
        }
        let on = on.scale_alpha(alpha * enabled);
        if let Some(content) = layout.children().next() {
            self.content.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                &renderer::Style {
                    icon_color: on,
                    text_color: on,
                    scale_factor: style.scale_factor,
                },
                content,
                cursor,
                viewport,
            );
        }
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        if self.on_press.is_some() && cursor.is_over(layout.bounds()) {
            mouse::Interaction::Pointer
        } else {
            mouse::Interaction::default()
        }
    }
}

impl<'a, Message: Clone + 'a> From<Key<'a, Message>> for Element<'a, Message> {
    fn from(key: Key<'a, Message>) -> Self {
        Element::new(key)
    }
}

/// What is behind the content of a [`Plate`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ground {
    None,
    /// Keeps text readable on any wallpaper.
    Card,
    /// A trace of the text colour.
    Tint,
    Accent,
}

/// Something on the resting page that does nothing when it is tapped, and
/// fades with the page. A swipe can start on it.
pub struct Plate<'a, Message> {
    content: Element<'a, Message>,
    ground: Ground,
    radius: f32,
    opacity: f32,
}

impl<'a, Message: 'a> Plate<'a, Message> {
    pub fn new(content: impl Into<Element<'a, Message>>) -> Self {
        Self {
            content: content.into(),
            ground: Ground::None,
            radius: 0.0,
            opacity: 1.0,
        }
    }

    pub fn ground(mut self, ground: Ground, radius: f32) -> Self {
        self.ground = ground;
        self.radius = radius;
        self
    }

    /// Opacity of the content.
    pub fn opacity(mut self, opacity: f32) -> Self {
        self.opacity = opacity;
        self
    }
}

/// The finger that touches a [`Plate`], and where it began.
#[derive(Debug, Default)]
struct PlateState(Option<(Option<touch::Finger>, Point)>);

impl<Message> Widget<Message, Theme, Renderer> for Plate<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<PlateState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(PlateState::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        let PlateState(touch) = tree.state.downcast_mut();
        match classify(event, cursor) {
            Some(Input::Down(finger, position))
                if touch.is_none() && layout.bounds().contains(position) =>
            {
                *touch = Some((finger, position));
            }
            Some(Input::Move(finger, position))
                if touch.is_some_and(|(own, start)| {
                    own == finger && position.distance(start) > SLOP
                }) =>
            {
                *touch = None;
            }
            Some(Input::Up(finger)) if touch.is_some_and(|(own, _)| own == finger) => {
                *touch = None;
                shell.capture_event();
            }
            Some(Input::Lost(finger)) if touch.is_some_and(|(own, _)| own == finger) => {
                *touch = None;
            }
            _ => {}
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let alpha = style.text_color.a;
        let accent = &theme.cosmic().accent_button;
        let card = &theme.cosmic().background(false).component;
        let ground = match self.ground {
            Ground::None => None,
            Ground::Card => Some(Color::from(card.base).scale_alpha(0.6 * alpha)),
            Ground::Tint => Some(style.text_color.scale_alpha(0.14)),
            Ground::Accent => Some(Color::from(accent.base).scale_alpha(alpha)),
        };
        if let Some(color) = ground {
            renderer.fill_quad(
                renderer::Quad {
                    bounds: layout.bounds(),
                    border: Border::default().rounded(self.radius),
                    ..renderer::Quad::default()
                },
                Background::Color(color),
            );
        }
        let mut style = faded(style, self.opacity);
        if self.ground == Ground::Accent {
            let on = Color::from(accent.on).scale_alpha(alpha * self.opacity);
            style.text_color = on;
            style.icon_color = on;
        }
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            &style,
            layout,
            cursor,
            viewport,
        );
    }
}

impl<'a, Message: 'a> From<Plate<'a, Message>> for Element<'a, Message> {
    fn from(plate: Plate<'a, Message>) -> Self {
        Element::new(plate)
    }
}

/// A square picture or icon that fades with the page.
pub struct Picture {
    data: icon::Data,
    symbolic: bool,
    side: f32,
    radius: f32,
}

impl Picture {
    pub fn icon(icon: icon::Handle, side: f32) -> Self {
        Self {
            data: icon.data,
            symbolic: icon.symbolic,
            side,
            radius: 0.0,
        }
    }

    pub fn image(image: image::Handle, side: f32, radius: f32) -> Self {
        Self {
            data: icon::Data::Image(image),
            symbolic: false,
            side,
            radius,
        }
    }
}

impl<Message> Widget<Message, Theme, Renderer> for Picture {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(self.side), Length::Fixed(self.side))
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        _limits: &layout::Limits,
    ) -> layout::Node {
        layout::Node::new(Size::new(self.side, self.side))
    }

    fn draw(
        &self,
        _tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let opacity = style.text_color.a;
        match &self.data {
            icon::Data::Image(handle) => image::Renderer::draw_image(
                renderer,
                image::Image {
                    border_radius: self.radius.into(),
                    ..image::Image::new(handle.clone())
                        .filter_method(image::FilterMethod::Linear)
                        .opacity(opacity)
                        .snap(true)
                },
                bounds,
                bounds,
            ),
            icon::Data::Svg(handle) => {
                let mut picture = svg::Svg::new(handle.clone());
                // The alpha of a colour filter is ignored.
                picture.color = self.symbolic.then_some(Color {
                    a: 1.0,
                    ..style.icon_color
                });
                picture.opacity = opacity;
                svg::Renderer::draw_svg(renderer, picture, bounds, bounds);
            }
        }
    }
}

impl<'a, Message: 'a> From<Picture> for Element<'a, Message> {
    fn from(picture: Picture) -> Self {
        Element::new(picture)
    }
}

/// Sideways offset of a shake that started `elapsed` ago, or `None` when it is over.
fn shake_offset(elapsed: Duration) -> Option<f32> {
    let t = elapsed.as_secs_f32() / SHAKE.as_secs_f32();
    (t < 1.0).then(|| (t * std::f32::consts::TAU * 3.0).sin() * 14.0 * (1.0 - t))
}

/// Shakes its content once whenever `count` changes.
pub struct Shake<'a, Message> {
    content: Element<'a, Message>,
    count: u32,
}

impl<'a, Message: 'a> Shake<'a, Message> {
    pub fn new(content: impl Into<Element<'a, Message>>, count: u32) -> Self {
        Self {
            content: content.into(),
            count,
        }
    }
}

struct ShakeState {
    count: u32,
    started: Option<Instant>,
    offset: f32,
}

impl<Message> Widget<Message, Theme, Renderer> for Shake<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<ShakeState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(ShakeState {
            count: self.count,
            started: None,
            offset: 0.0,
        })
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<ShakeState>();
        if state.count != self.count {
            state.count = self.count;
            state.started = Some(Instant::now());
        }
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            let state = tree.state.downcast_mut::<ShakeState>();
            if let Some(started) = state.started {
                match shake_offset(now.saturating_duration_since(started)) {
                    Some(offset) => state.offset = offset,
                    None => {
                        state.offset = 0.0;
                        state.started = None;
                    }
                }
                shell.request_redraw();
            }
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let offset = Vector::new(tree.state.downcast_ref::<ShakeState>().offset, 0.0);
        renderer.with_translation(offset, |renderer| {
            self.content.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                layout,
                cursor,
                &(*viewport - offset),
            );
        });
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

impl<'a, Message: 'a> From<Shake<'a, Message>> for Element<'a, Message> {
    fn from(shake: Shake<'a, Message>) -> Self {
        Element::new(shake)
    }
}

/// Text that a key press types, if it types any.
pub fn typed_text(modifiers: keyboard::Modifiers, text: Option<&str>) -> Option<&str> {
    if modifiers.logo() || modifiers.control() || modifiers.alt() {
        return None;
    }
    text.filter(|text| !text.is_empty() && !text.chars().any(char::is_control))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEIGHT: f32 = 800.0;
    const FINGER: Option<touch::Finger> = Some(touch::Finger(1));

    fn swipe(slide: &mut Slide, from: f32, to: f32, ms: u64) -> Option<Release> {
        let start = Instant::now();
        slide.press(FINGER, Point::new(400.0, from), start);
        let steps = (ms / 10).max(1);
        for i in 1..=steps {
            let y = from + (to - from) * i as f32 / steps as f32;
            let now = start + Duration::from_millis(i * 10);
            slide.drag(FINGER, Point::new(400.0, y), now, HEIGHT);
        }
        slide.release(FINGER, start + Duration::from_millis(steps * 10))
    }

    #[test]
    fn tap_is_not_a_swipe() {
        let mut slide = Slide::new(false);
        assert_eq!(swipe(&mut slide, 500.0, 495.0, 50), Some(Release::Tap));
        assert_eq!(slide.progress, 0.0);
    }

    #[test]
    fn long_swipe_up_opens() {
        let mut slide = Slide::new(false);
        assert_eq!(swipe(&mut slide, 700.0, 500.0, 900), Some(Release::Open));
        assert!(slide.progress > 0.8);
    }

    #[test]
    fn short_slow_swipe_springs_back() {
        let mut slide = Slide::new(false);
        assert_eq!(swipe(&mut slide, 700.0, 650.0, 500), Some(Release::Close));
    }

    #[test]
    fn short_flick_opens() {
        let mut slide = Slide::new(false);
        assert_eq!(swipe(&mut slide, 700.0, 640.0, 60), Some(Release::Open));
    }

    #[test]
    fn swipe_down_closes() {
        let mut slide = Slide::new(true);
        assert_eq!(swipe(&mut slide, 200.0, 420.0, 400), Some(Release::Close));
    }

    #[test]
    fn second_finger_is_ignored() {
        let mut slide = Slide::new(false);
        let now = Instant::now();
        slide.press(FINGER, Point::new(1.0, 700.0), now);
        let other = Some(touch::Finger(2));
        slide.press(other, Point::new(1.0, 700.0), now);
        assert!(!slide.drag(other, Point::new(1.0, 100.0), now, HEIGHT));
        assert_eq!(slide.release(other, now), None);
        assert!(slide.drag.is_some());
    }

    #[test]
    fn animation_settles_and_stops() {
        let mut slide = Slide::new(false);
        slide.target = 1.0;
        let mut now = Instant::now();
        let mut frames = 0;
        while slide.step(now) {
            now += Duration::from_millis(16);
            frames += 1;
            assert!(frames < 40, "must settle quickly");
        }
        assert_eq!(slide.progress, 1.0);
        assert!(!slide.step(now));
    }

    #[test]
    fn shake_ends() {
        assert!(shake_offset(Duration::from_millis(30)).is_some_and(|x| x.abs() > 1.0));
        assert_eq!(shake_offset(SHAKE), None);
    }

    #[test]
    fn shortcuts_and_control_characters_type_nothing() {
        use keyboard::Modifiers;
        assert_eq!(typed_text(Modifiers::SHIFT, Some("A")), Some("A"));
        assert_eq!(typed_text(Modifiers::CTRL, Some("a")), None);
        assert_eq!(typed_text(Modifiers::empty(), Some("\u{8}")), None);
        assert_eq!(typed_text(Modifiers::empty(), None), None);
    }
}

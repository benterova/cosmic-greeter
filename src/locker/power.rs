// SPDX-License-Identifier: GPL-3.0-only

//! Whether the screen is on.
//!
//! No surface gets frame callbacks while the screen is off, so what the locker draws in that time may
//! never be shown. The compositor tells through the output power protocol when the screen comes on.

use cosmic::cctk::sctk::reexports::protocols_wlr::output_power_management::v1::client::{
    zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1,
    zwlr_output_power_v1::{self, Mode, ZwlrOutputPowerV1},
};
use cosmic::iced::futures::channel::mpsc::{Sender, UnboundedSender, unbounded};
use cosmic::iced::futures::{SinkExt, StreamExt};
use cosmic::iced::{Subscription, stream};
use std::any::TypeId;
use std::collections::HashMap;
use wayland_client::protocol::{wl_output::WlOutput, wl_registry};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop};

/// Sends true when a screen comes on, and false when it goes off.
pub fn subscription() -> Subscription<bool> {
    struct Power;
    Subscription::run_with(TypeId::of::<Power>(), |_| {
        stream::channel(4, |mut events: Sender<bool>| async move {
            let (sender, mut changes) = unbounded();
            std::thread::spawn(move || {
                if let Err(err) = follow(sender) {
                    tracing::warn!("cannot follow the power of the screen: {err}");
                }
            });
            while let Some(on) = changes.next().await {
                _ = events.send(on).await;
            }
            futures_util::future::pending().await
        })
    })
}

fn follow(sender: UnboundedSender<bool>) -> Result<(), Box<dyn std::error::Error>> {
    let connection = Connection::connect_to_env()?;
    let mut queue = connection.new_event_queue();
    connection.display().get_registry(&queue.handle(), ());
    let mut screens = Screens { sender, manager: None, outputs: HashMap::new() };
    loop {
        queue.blocking_dispatch(&mut screens)?;
    }
}

struct Screens {
    sender: UnboundedSender<bool>,
    manager: Option<ZwlrOutputPowerManagerV1>,
    outputs: HashMap<u32, (WlOutput, Option<ZwlrOutputPowerV1>)>,
}

impl Screens {
    /// The manager and the outputs are announced in any order.
    fn watch(&mut self, queue: &QueueHandle<Self>) {
        let Some(manager) = &self.manager else { return };
        for (output, power) in self.outputs.values_mut() {
            power.get_or_insert_with(|| manager.get_output_power(output, queue, ()));
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Screens {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, .. } => {
                if interface == WlOutput::interface().name {
                    let output = registry.bind(name, 1, queue, ());
                    state.outputs.insert(name, (output, None));
                } else if interface == ZwlrOutputPowerManagerV1::interface().name {
                    state.manager = Some(registry.bind(name, 1, queue, ()));
                }
                state.watch(queue);
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some((_, Some(power))) = state.outputs.remove(&name) {
                    power.destroy();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputPowerV1, ()> for Screens {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputPowerV1,
        event: zwlr_output_power_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_output_power_v1::Event::Mode { mode: WEnum::Value(mode) } = event {
            _ = state.sender.unbounded_send(mode == Mode::On);
        }
    }
}

delegate_noop!(Screens: ignore WlOutput);
delegate_noop!(Screens: ZwlrOutputPowerManagerV1);

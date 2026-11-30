//! One downward wheel notch through `zwlr_virtual_pointer_v1`.
//!
//! This never sends `motion` or `motion_absolute`. Hyprland warps the real
//! cursor on absolute motion, and automatic scrolling has to leave it put.
//! The caller checks the cursor before and after.

use anyhow::{bail, Context, Result};
use std::time::Instant;
use wayland_client::protocol::wl_pointer::{Axis, AxisSource};
use wayland_client::protocol::{wl_output, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_wlr::virtual_pointer::v1::client::{zwlr_virtual_pointer_manager_v1 as mgr, zwlr_virtual_pointer_v1 as vp};

struct Out {
    output: wl_output::WlOutput,
    name: String,
}

struct State {
    mgr: Option<mgr::ZwlrVirtualPointerManagerV1>,
    seat: Option<wl_seat::WlSeat>,
    outputs: Vec<Out>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(state: &mut Self, reg: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        let wl_registry::Event::Global { name, interface, version } = event else { return };
        match interface.as_str() {
            "zwlr_virtual_pointer_manager_v1" => {
                state.mgr = Some(reg.bind(name, version.min(2), qh, ()));
            }
            "wl_seat" if state.seat.is_none() => {
                state.seat = Some(reg.bind(name, version.min(7), qh, ()));
            }
            "wl_output" => {
                let output = reg.bind(name, version.min(4), qh, ());
                state.outputs.push(Out { output, name: String::new() });
            }
            _ => {}
        }
    }
}

impl Dispatch<mgr::ZwlrVirtualPointerManagerV1, ()> for State {
    fn event(_: &mut Self, _: &mgr::ZwlrVirtualPointerManagerV1, _: mgr::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<vp::ZwlrVirtualPointerV1, ()> for State {
    fn event(_: &mut Self, _: &vp::ZwlrVirtualPointerV1, _: vp::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(_: &mut Self, _: &wl_seat::WlSeat, _: wl_seat::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(state: &mut Self, proxy: &wl_output::WlOutput, event: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_output::Event::Name { name } = event {
            if let Some(slot) = state.outputs.iter_mut().find(|slot| slot.output == *proxy) {
                slot.name = name;
            }
        }
    }
}

/// Scroll downward by `ticks` wheel notches on `output_name`, then stop and destroy the pointer.
pub fn wheel_down(output_name: &str, ticks: i32) -> Result<()> {
    if ticks <= 0 {
        return Ok(());
    }
    let conn = Connection::connect_to_env().context("connecting to Wayland")?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    let mut state = State { mgr: None, seat: None, outputs: Vec::new() };
    queue.roundtrip(&mut state).context("wayland registry")?;
    queue.roundtrip(&mut state).context("wayland output names")?;

    let mgr = state.mgr.clone().context("compositor has no zwlr_virtual_pointer_manager_v1")?;
    let output = pick_output(&state.outputs, output_name)?;
    let ptr = mgr.create_virtual_pointer_with_output(state.seat.as_ref(), Some(&output), &qh, ());

    let t0 = Instant::now();
    let now = || t0.elapsed().as_millis() as u32;
    ptr.axis_source(AxisSource::Wheel);
    ptr.axis_discrete(now(), Axis::VerticalScroll, 15.0 * ticks as f64, ticks);
    ptr.axis(now(), Axis::VerticalScroll, 15.0 * ticks as f64);
    ptr.frame();
    ptr.axis_stop(now(), Axis::VerticalScroll);
    ptr.frame();
    queue.roundtrip(&mut state).context("sending the wheel")?;
    ptr.destroy();
    queue.roundtrip(&mut state).context("destroying the virtual pointer")?;
    Ok(())
}

fn pick_output(outputs: &[Out], output_name: &str) -> Result<wl_output::WlOutput> {
    if let Some(output) = outputs.iter().find(|output| output.name == output_name) {
        return Ok(output.output.clone());
    }
    if outputs.len() == 1 {
        tracing::warn!("wl_output \"{}\" does not match {output_name}; the only output is used", outputs[0].name);
        return Ok(outputs[0].output.clone());
    }
    let seen: Vec<&str> = outputs.iter().map(|output| output.name.as_str()).collect();
    bail!("no wl_output named {output_name} (saw {})", seen.join(", "));
}

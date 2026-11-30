//! Downward scrolling capture.
//!
//! The area picker closes before the first sample. Each sample is a fresh grim
//! region with the cursor omitted, taken on a worker so the UI can cancel.
//! The HUD does not take an exclusive keyboard grab, so the page still receives the wheel. It is hidden while grim runs only when it overlaps the selected region. Finish stitches one frame and hands it
//! to the normal post-capture path. Cancel discards every sample.
//!
//! Controls live in this process: `--wait` is a separate instance, so a second
//! CLI invocation would not reach this session.
//!
//! Automatic mode (`scroll --auto`) sends wheel notches through
//! zwlr_virtual_pointer_v1 and never moves the pointer. It runs only while the
//! pointer is already on the region. Unchanged samples are no progress, not
//! the end of the page.

use super::grim;
use super::stitch::{self, Direction, Limits, Sample, ScrollMode, StitchError, Viewport};
use super::vpointer;
use super::{hypr, Frame, Rect};
use crate::app::{CaptureGuard, Omacapture};
use crate::capture::CaptureMode;
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Live,
    Finishing,
    Closed,
}

struct Session {
    gb: Rc<Omacapture>,
    viewport: Viewport,
    samples: Vec<Sample>,
    stitched_height: u32,
    limits: Limits,
    window: gtk::Window,
    status: gtk::Label,
    sample_btn: gtk::Button,
    finish_btn: gtk::Button,
    busy: bool,
    finish_after: bool,
    phase: Phase,
    released: bool,
    cancel_flag: Arc<AtomicBool>,
    hold: Option<(gio::ApplicationHoldGuard, CaptureGuard)>,
    seq: u32,
    auto: bool,
    still: u32,
    hud: Rect,
    hud_overlaps: bool,
    auto_btn: gtk::Button,
}

thread_local! {
    static LIVE: RefCell<Vec<Rc<RefCell<Session>>>> = const { RefCell::new(Vec::new()) };
}

pub fn begin(gb: &Rc<Omacapture>, rect: Rect, mode: ScrollMode, capture: CaptureGuard) {
    let (viewport, monitor, output) = match resolve(rect) {
        Ok(v) => v,
        Err(msg) => {
            notify(gb, &msg);
            crate::app::report_wait_error(gb, &msg);
            return;
        }
    };

    let hold = (gb.app.hold(), capture);
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel_flag);
    let (tx, rx) = mpsc::channel();
    let logical = viewport.logical;
    let scale = viewport.scale;
    std::thread::spawn(move || {
        let _ = tx.send(grim::capture_region_bounded(logical, scale, false, Duration::from_secs(5), &flag));
    });

    let gb = gb.clone();
    let mut payload = Some((viewport, monitor, output, hold, cancel_flag, mode));
    glib::timeout_add_local(Duration::from_millis(30), move || match rx.try_recv() {
        Ok(Ok(frame)) => {
            let (mut viewport, monitor, output, hold, cancel_flag, mode) = payload.take().expect("payload");
            if frame.height() == 0 || frame.width() == 0 {
                drop(hold);
                let msg = "Capture came back empty";
                notify(&gb, msg);
                crate::app::report_wait_error(&gb, msg);
                return glib::ControlFlow::Break;
            }
            viewport.scale = frame.height() as f64 / viewport.logical.h.max(1) as f64;
            let limits = Limits::default();
            if frame.height() < limits.min_overlap_px.saturating_mul(2) || frame.width() < 8 {
                drop(hold);
                let msg = "Select a taller region";
                notify(&gb, msg);
                crate::app::report_wait_error(&gb, msg);
                return glib::ControlFlow::Break;
            }
            open_hud(gb.clone(), viewport, monitor, output, frame.image, hold, cancel_flag, limits, mode);
            glib::ControlFlow::Break
        }
        Ok(Err(e)) => {
            if let Some((_, _, _, hold, _, _)) = payload.take() {
                drop(hold);
            }
            let msg = format!("Capture failed: {e}");
            notify(&gb, &msg);
            crate::app::report_wait_error(&gb, &msg);
            glib::ControlFlow::Break
        }
        Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
        Err(mpsc::TryRecvError::Disconnected) => {
            if let Some((_, _, _, hold, _, _)) = payload.take() {
                drop(hold);
            }
            let msg = "Capture failed";
            notify(&gb, msg);
            crate::app::report_wait_error(&gb, msg);
            glib::ControlFlow::Break
        }
    });
}

fn open_hud(
    gb: Rc<Omacapture>,
    viewport: Viewport,
    monitor: gdk::Monitor,
    output: Rect,
    image: image::RgbaImage,
    hold: (gio::ApplicationHoldGuard, CaptureGuard),
    cancel_flag: Arc<AtomicBool>,
    limits: Limits,
    mode: ScrollMode,
) {
    tracing::info!("scroll on {} {}x{}", viewport.output, viewport.logical.w, viewport.logical.h);
    let cursor = hypr::cursor_pos().ok().map(|pos| (pos.x, pos.y)).unwrap_or((viewport.logical.right(), viewport.logical.bottom()));
    let (hud, hud_overlaps) = place_hud(output, viewport.logical, cursor);
    let window = gtk::Window::new();
    window.set_application(Some(&gb.app));
    window.init_layer_shell();
    window.set_layer(Layer::Overlay);
    window.set_namespace(Some("omacapture-scroll"));
    window.set_monitor(Some(&monitor));
    window.set_anchor(Edge::Top, true);
    window.set_anchor(Edge::Left, true);
    window.set_margin(Edge::Left, (hud.x - output.x).max(0));
    window.set_margin(Edge::Top, (hud.y - output.y).max(0));
    // -1: margins count from the output edge, not below the bar, as place_hud assumes.
    window.set_exclusive_zone(-1);
    window.set_keyboard_mode(KeyboardMode::OnDemand);
    window.set_decorated(false);
    window.set_resizable(false);
    window.add_css_class("omacapture-window");

    let status = gtk::Label::new(Some("1  ·  scroll the page, then Sample"));
    status.set_xalign(0.0);
    status.set_margin_start(6);
    status.set_margin_end(6);
    status.set_single_line_mode(true);
    status.set_max_width_chars(28);
    let sample_btn = gtk::Button::with_label("Sample");
    sample_btn.add_css_class("suggested-action");
    sample_btn.set_can_focus(false);
    let auto_btn = gtk::Button::with_label("Auto");
    auto_btn.set_can_focus(false);
    auto_btn.set_visible(mode == ScrollMode::Automatic);
    let finish_btn = gtk::Button::with_label("Finish");
    finish_btn.set_can_focus(false);
    let cancel_btn = gtk::Button::with_label("Cancel");
    cancel_btn.set_can_focus(false);

    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    bar.add_css_class("toolbar");
    bar.set_margin_top(4);
    bar.set_margin_bottom(4);
    bar.set_margin_start(4);
    bar.set_margin_end(4);
    bar.set_width_request(540);
    bar.append(&status);
    bar.append(&sample_btn);
    bar.append(&auto_btn);
    bar.append(&finish_btn);
    bar.append(&cancel_btn);
    window.set_child(Some(&bar));

    let height = image.height();
    let session = Rc::new(RefCell::new(Session {
        gb,
        viewport,
        samples: vec![Sample { image, seq: 1 }],
        stitched_height: height,
        limits,
        window: window.clone(),
        status: status.clone(),
        sample_btn: sample_btn.clone(),
        finish_btn: finish_btn.clone(),
        busy: false,
        finish_after: false,
        phase: Phase::Live,
        released: false,
        cancel_flag,
        hold: Some(hold),
        seq: 2,
        auto: false,
        still: 0,
        hud,
        hud_overlaps,
        auto_btn: auto_btn.clone(),
    }));
    LIVE.with(|live| live.borrow_mut().push(Rc::clone(&session)));
    let weak = Rc::downgrade(&session);

    let w = weak.clone();
    sample_btn.connect_clicked(move |_| {
        if let Some(s) = w.upgrade() {
            sample_one(&s);
        }
    });
    let w = weak.clone();
    auto_btn.connect_clicked(move |_| {
        if let Some(s) = w.upgrade() {
            stop_auto(&s);
        }
    });
    let w = weak.clone();
    finish_btn.connect_clicked(move |_| {
        if let Some(s) = w.upgrade() {
            request_finish(&s);
        }
    });
    let w = weak.clone();
    cancel_btn.connect_clicked(move |_| {
        if let Some(s) = w.upgrade() {
            shutdown(&s, true);
        }
    });

    let keys = gtk::EventControllerKey::new();
    let w = weak.clone();
    keys.connect_key_pressed(move |_, key, _, _| {
        let Some(s) = w.upgrade() else { return glib::Propagation::Proceed };
        match key {
            gdk::Key::s | gdk::Key::S => sample_one(&s),
            gdk::Key::a | gdk::Key::A => stop_auto(&s),
            gdk::Key::Return | gdk::Key::KP_Enter => request_finish(&s),
            gdk::Key::Escape => shutdown(&s, true),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    window.add_controller(keys);

    let w = weak;
    window.connect_close_request(move |_| {
        if let Some(s) = w.upgrade() {
            shutdown(&s, false);
        }
        glib::Propagation::Proceed
    });

    window.present();
    if mode == ScrollMode::Automatic {
        let s = Rc::clone(&session);
        glib::idle_add_local_once(move || start_auto(&s));
    }
}

fn sample_one(s: &Rc<RefCell<Session>>) {
    let at_cap = {
        let sess = s.borrow();
        if sess.phase != Phase::Live || sess.busy || sess.released {
            return;
        }
        sess.samples.len() as u32 >= sess.limits.max_samples
    };
    if at_cap {
        note(s, "Sample limit reached");
        request_finish(s);
        return;
    }
    let hide = {
        let mut sess = s.borrow_mut();
        sess.auto = false;
        sess.auto_btn.set_visible(false);
        sess.busy = true;
        sess.sample_btn.set_sensitive(false);
        sess.finish_btn.set_sensitive(false);
        let hide = sess.hud_overlaps;
        if hide {
            sess.window.set_visible(false);
        }
        hide
    };
    let s2 = Rc::clone(s);
    if hide {
        glib::timeout_add_local_once(Duration::from_millis(40), move || spawn_capture(s2));
    } else {
        spawn_capture(s2);
    }
}

fn spawn_capture(s: Rc<RefCell<Session>>) {
    let (rect, scale, flag, live) = {
        let sess = s.borrow();
        (sess.viewport.logical, sess.viewport.scale, Arc::clone(&sess.cancel_flag), sess.phase == Phase::Live && !sess.released)
    };
    if !live {
        return;
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(grim::capture_region_bounded(rect, scale, false, Duration::from_secs(5), &flag));
    });
    glib::timeout_add_local(Duration::from_millis(30), move || match rx.try_recv() {
        Ok(result) => {
            on_sample(&s, result);
            glib::ControlFlow::Break
        }
        Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
        Err(mpsc::TryRecvError::Disconnected) => {
            on_sample(&s, Err(anyhow::anyhow!("capture failed")));
            glib::ControlFlow::Break
        }
    });
}

fn on_sample(s: &Rc<RefCell<Session>>, result: anyhow::Result<Frame>) {
    let follow_up = {
        let mut sess = s.borrow_mut();
        if sess.phase != Phase::Live || sess.released {
            return;
        }
        sess.window.set_visible(true);
        sess.busy = false;
        sess.sample_btn.set_sensitive(true);
        sess.finish_btn.set_sensitive(true);
        let note_text = match result {
            Ok(frame) => match accept(&mut sess, frame.image) {
                Take::Stored => None,
                Take::Unchanged => Some("No movement since the last sample".into()),
                Take::Dropped(msg) => Some(msg),
            },
            Err(e) => Some(format!("Capture failed: {e}")),
        };
        let finish = sess.finish_after;
        sess.finish_after = false;
        (note_text, finish)
    };
    if let Some(text) = follow_up.0 {
        note(s, &text);
    }
    if follow_up.1 {
        request_finish(s);
    }
}

enum Take {
    Stored,
    Unchanged,
    /// Not stored, or stored and then capped (`finish_after`).
    Dropped(String),
}

fn accept(sess: &mut Session, image: image::RgbaImage) -> Take {
    if image.dimensions() != sess.samples[0].image.dimensions() {
        return Take::Dropped("Frame size changed; sample dropped".into());
    }
    let shift = match stitch::measure(&sess.samples.last().unwrap().image, &image, &sess.limits, sess.viewport.scale) {
        Ok(shift) => shift,
        Err(StitchError::Reversed) => return Take::Dropped("Scroll downward only".into()),
        Err(StitchError::NoOverlap) => return Take::Dropped("No overlap — scroll a shorter distance".into()),
        Err(StitchError::SizeMismatch) => return Take::Dropped("Frame size changed; sample dropped".into()),
        Err(err) => return Take::Dropped(err.to_string()),
    };
    if shift.ambiguous {
        tracing::info!("uncertain seam dy {}", shift.dy);
        return Take::Dropped("Uncertain seam — scroll a different distance".into());
    }
    if shift.dy < 0 {
        return Take::Dropped("Scroll downward only".into());
    }
    if shift.dy == 0 {
        return Take::Unchanged;
    }
    let next = sess.stitched_height.saturating_add(shift.dy as u32);
    if next > sess.limits.max_height_px {
        sess.finish_after = true;
        return Take::Dropped("Height limit reached".into());
    }
    sess.stitched_height = next;
    let n = sess.samples.len() as u32 + 1;
    let sample = Sample { image, seq: sess.seq };
    tracing::debug!("kept scroll sample {}", sample.seq);
    sess.samples.push(sample);
    sess.seq += 1;
    let hint = if sess.auto { "scrolling" } else { "scroll the page, then Sample" };
    sess.status.set_text(&format!("{n}  ·  {hint}"));
    if n >= sess.limits.max_samples {
        sess.finish_after = true;
        return Take::Dropped("Sample limit reached".into());
    }
    Take::Stored
}

fn stop_auto(s: &Rc<RefCell<Session>>) {
    let stopped = {
        let mut sess = s.borrow_mut();
        if sess.auto {
            sess.auto = false;
            sess.auto_btn.set_visible(false);
            true
        } else {
            false
        }
    };
    if stopped {
        note(s, "Automatic scrolling stopped");
    }
}

fn start_auto(s: &Rc<RefCell<Session>>) {
    let ready = {
        let sess = s.borrow();
        sess.phase == Phase::Live && !sess.busy && !sess.released && !sess.auto
    };
    if !ready {
        return;
    }
    match pointer_on_page(&s.borrow()) {
        Ok(true) => {}
        Ok(false) => {
            note(s, "Point at the page to scroll automatically");
            s.borrow().auto_btn.set_visible(false);
            return;
        }
        Err(err) => {
            note(s, &format!("Can't read the pointer: {err}"));
            s.borrow().auto_btn.set_visible(false);
            return;
        }
    }
    if s.borrow().hud_overlaps {
        note(s, "Select a smaller region so the controls stay outside it");
        s.borrow().auto_btn.set_visible(false);
        return;
    }
    {
        let mut sess = s.borrow_mut();
        sess.auto = true;
        sess.still = 0;
        sess.auto_btn.set_label("Stop");
        sess.auto_btn.set_visible(true);
    }
    auto_step(s);
}

fn pointer_on_page(sess: &Session) -> anyhow::Result<bool> {
    let pos = hypr::cursor_pos()?;
    if inside_pad(sess.hud, pos.x, pos.y, 6) {
        return Ok(false);
    }
    Ok(inside(sess.viewport.logical, pos.x, pos.y))
}

fn inside(rect: Rect, x: i32, y: i32) -> bool {
    inside_pad(rect, x, y, 8)
}

fn inside_pad(rect: Rect, x: i32, y: i32, pad: i32) -> bool {
    x >= rect.x - pad && y >= rect.y - pad && x <= rect.right() + pad && y <= rect.bottom() + pad
}

enum Step {
    Frame(image::RgbaImage),
    Moved,
    Left,
    Stopped,
    Failed(String),
}

enum Next {
    Continue,
    Finish,
    Note(String),
    NoteFinish(String),
    Quiet,
}

fn auto_step(s: &Rc<RefCell<Session>>) {
    let hide = {
        let mut sess = s.borrow_mut();
        if !sess.auto || sess.phase != Phase::Live || sess.busy || sess.released {
            return;
        }
        if sess.samples.len() as u32 >= sess.limits.max_samples {
            drop(sess);
            request_finish(s);
            return;
        }
        sess.busy = true;
        sess.sample_btn.set_sensitive(false);
        sess.finish_btn.set_sensitive(true);
        false
    };
    let s2 = Rc::clone(s);
    if hide {
        glib::timeout_add_local_once(Duration::from_millis(40), move || spawn_auto(s2));
    } else {
        spawn_auto(s2);
    }
}

fn spawn_auto(s: Rc<RefCell<Session>>) {
    let (output, rect, scale, flag, limits, live) = {
        let sess = s.borrow();
        (
            sess.viewport.output.clone(),
            sess.viewport.logical,
            sess.viewport.scale,
            Arc::clone(&sess.cancel_flag),
            sess.limits,
            sess.phase == Phase::Live && !sess.released && sess.auto,
        )
    };
    if !live {
        let mut sess = s.borrow_mut();
        sess.busy = false;
        sess.sample_btn.set_sensitive(true);
        sess.finish_btn.set_sensitive(true);
        return;
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(drive_auto(output, rect, scale, limits, flag));
    });
    glib::timeout_add_local(Duration::from_millis(30), move || match rx.try_recv() {
        Ok(step) => {
            on_auto(&s, step);
            glib::ControlFlow::Break
        }
        Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
        Err(mpsc::TryRecvError::Disconnected) => {
            on_auto(&s, Step::Failed("scroll failed".into()));
            glib::ControlFlow::Break
        }
    });
}

fn drive_auto(output: String, rect: Rect, scale: f64, limits: Limits, flag: Arc<AtomicBool>) -> Step {
    if flag.load(Ordering::Relaxed) {
        return Step::Stopped;
    }
    let before = match hypr::cursor_pos() {
        Ok(pos) => pos,
        Err(err) => return Step::Failed(format!("Can't read the pointer: {err}")),
    };
    if !inside(rect, before.x, before.y) {
        return Step::Left;
    }
    if let Err(err) = vpointer::wheel_down(&output, 1) {
        return Step::Failed(err.to_string());
    }
    let after = match hypr::cursor_pos() {
        Ok(pos) => pos,
        Err(err) => return Step::Failed(format!("Can't read the pointer: {err}")),
    };
    if (after.x - before.x).abs() > 1 || (after.y - before.y).abs() > 1 {
        return Step::Moved;
    }
    let mut prev: Option<image::RgbaImage> = None;
    for _ in 0..8 {
        if flag.load(Ordering::Relaxed) {
            return Step::Stopped;
        }
        std::thread::sleep(Duration::from_millis(80));
        let frame = match grim::capture_region_bounded(rect, scale, false, Duration::from_secs(5), &flag) {
            Ok(frame) => frame,
            Err(err) => return Step::Failed(format!("Capture failed: {err}")),
        };
        if let Some(prev_image) = &prev {
            if stable(prev_image, &frame.image, &limits, scale) {
                return Step::Frame(frame.image);
            }
        }
        prev = Some(frame.image);
    }
    Step::Failed("Page didn't settle".into())
}

fn stable(prev: &image::RgbaImage, next: &image::RgbaImage, limits: &Limits, scale: f64) -> bool {
    matches!(stitch::measure(prev, next, limits, scale), Ok(shift) if shift.dy == 0 && !shift.ambiguous)
}

fn on_auto(s: &Rc<RefCell<Session>>, step: Step) {
    let next = {
        let mut sess = s.borrow_mut();
        if sess.phase != Phase::Live || sess.released {
            return;
        }
        sess.busy = false;
        sess.sample_btn.set_sensitive(true);
        sess.finish_btn.set_sensitive(true);
        if !sess.auto {
            if let Step::Frame(image) = step {
                let _ = accept(&mut sess, image);
            }
            if sess.finish_after {
                Next::Finish
            } else {
                Next::Quiet
            }
        } else {
            match step {
                Step::Stopped => Next::Quiet,
                Step::Moved => {
                    sess.auto = false;
                    sess.auto_btn.set_visible(false);
                    if sess.finish_after {
                        Next::NoteFinish("Pointer moved; automatic scrolling stopped".into())
                    } else {
                        Next::Note("Pointer moved; automatic scrolling stopped".into())
                    }
                }
                Step::Left => {
                    sess.auto = false;
                    sess.auto_btn.set_visible(false);
                    if sess.finish_after {
                        Next::NoteFinish("Point at the page to scroll automatically".into())
                    } else {
                        Next::Note("Point at the page to scroll automatically".into())
                    }
                }
                Step::Failed(msg) => {
                    let finish = sess.finish_after;
                    sess.auto = false;
                    sess.auto_btn.set_visible(false);
                    if finish {
                        Next::NoteFinish(msg)
                    } else {
                        Next::Note(msg)
                    }
                }
                Step::Frame(image) => match accept(&mut sess, image) {
                    Take::Stored => {
                        sess.still = 0;
                        if sess.finish_after {
                            Next::Finish
                        } else {
                            Next::Continue
                        }
                    }
                    Take::Unchanged => {
                        sess.still += 1;
                        if sess.still >= sess.limits.end_still_frames {
                            sess.auto = false;
                            sess.auto_btn.set_visible(false);
                            if sess.samples.len() >= 2 {
                                Next::NoteFinish("Page stopped moving".into())
                            } else {
                                Next::Note("Page didn't move".into())
                            }
                        } else {
                            Next::Continue
                        }
                    }
                    Take::Dropped(msg) => {
                        // A later notch can jump past the overlap. The frames already
                        // kept are a finished scroll, so save that prefix.
                        let prefix = sess.samples.len() >= 2;
                        let capped = sess.finish_after;
                        sess.auto = false;
                        sess.auto_btn.set_visible(false);
                        if capped {
                            Next::NoteFinish(msg)
                        } else if prefix {
                            Next::NoteFinish(format!("{msg}. Saved the frames that overlapped"))
                        } else {
                            Next::Note(msg)
                        }
                    }
                },
            }
        }
    };
    match next {
        Next::Quiet => {}
        Next::Continue => {
            let s2 = Rc::clone(s);
            glib::timeout_add_local_once(Duration::from_millis(40), move || auto_step(&s2));
        }
        Next::Finish => request_finish(s),
        Next::Note(msg) => note(s, &msg),
        Next::NoteFinish(msg) => {
            note(s, &msg);
            request_finish(s);
        }
    }
}

fn request_finish(s: &Rc<RefCell<Session>>) {
    let job = {
        let mut sess = s.borrow_mut();
        if sess.released || sess.phase != Phase::Live {
            return;
        }
        if sess.busy {
            sess.finish_after = true;
            return;
        }
        if sess.samples.is_empty() {
            drop(sess);
            shutdown(s, true);
            return;
        }
        sess.phase = Phase::Finishing;
        sess.cancel_flag.store(true, Ordering::Relaxed);
        let samples = std::mem::take(&mut sess.samples);
        let scale = sess.viewport.scale;
        let limits = sess.limits;
        let gb = Rc::clone(&sess.gb);
        let hold = sess.hold.take();
        let window = sess.window.clone();
        (samples, scale, limits, gb, hold, window)
    };
    let (samples, scale, limits, gb, hold, window) = job;
    spawn_stitch(samples, scale, limits, gb, hold);
    window.close();
}

fn spawn_stitch(
    samples: Vec<Sample>,
    scale: f64,
    limits: Limits,
    gb: Rc<Omacapture>,
    hold: Option<(gio::ApplicationHoldGuard, CaptureGuard)>,
) {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(stitch::stitch(&samples, Direction::Down, &limits, scale));
    });
    let hold = RefCell::new(hold);
    glib::timeout_add_local(Duration::from_millis(30), move || match rx.try_recv() {
        Ok(Ok(image)) => {
            let frame = Frame { image, scale };
            crate::postcapture::handle(&gb, frame, CaptureMode::Scroll);
            drop(hold.borrow_mut().take());
            glib::ControlFlow::Break
        }
        Ok(Err(err)) => {
            let msg = match err {
                StitchError::NoOverlap => "Couldn't stitch; an overlap was uncertain, so nothing was saved",
                StitchError::Reversed => "Scroll went the wrong way, so nothing was saved",
                StitchError::TooTall => "The stitched image is too tall, so nothing was saved",
                StitchError::SizeMismatch => "Frame sizes changed, so nothing was saved",
                StitchError::Empty => "Nothing to stitch",
            };
            notify(&gb, msg);
            crate::app::report_wait_error(&gb, msg);
            drop(hold.borrow_mut().take());
            glib::ControlFlow::Break
        }
        Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
        Err(mpsc::TryRecvError::Disconnected) => {
            notify(&gb, "Stitch failed");
            crate::app::report_wait_error(&gb, "Stitch failed");
            drop(hold.borrow_mut().take());
            glib::ControlFlow::Break
        }
    });
}

fn shutdown(s: &Rc<RefCell<Session>>, close_window: bool) {
    let (window, report) = {
        let mut sess = s.borrow_mut();
        if sess.released {
            return;
        }
        sess.released = true;
        let cancel = sess.phase == Phase::Live;
        sess.phase = if sess.phase == Phase::Finishing { Phase::Finishing } else { Phase::Closed };
        if cancel {
            sess.cancel_flag.store(true, Ordering::Relaxed);
            sess.hold.take();
        }
        (sess.window.clone(), cancel.then(|| Rc::clone(&sess.gb)))
    };
    if let Some(gb) = report {
        crate::app::report_wait_result(&gb, None, 0, 0);
    }
    forget(s);
    let keep = Rc::clone(s);
    glib::idle_add_local_once(move || drop(keep));
    if close_window {
        window.close();
    }
}

fn forget(s: &Rc<RefCell<Session>>) {
    LIVE.with(|live| live.borrow_mut().retain(|other| !Rc::ptr_eq(other, s)));
}

fn note(s: &Rc<RefCell<Session>>, text: &str) {
    let gb = {
        let sess = s.borrow();
        if sess.phase != Phase::Live {
            return;
        }
        sess.status.set_text(text);
        Rc::clone(&sess.gb)
    };
    notify(&gb, text);
}

fn notify(gb: &Omacapture, body: &str) {
    tracing::info!("{body}");
    crate::notify::send(gb.app.upcast_ref::<gtk::Application>(), "scroll", "Scrolling capture", body, None);
}

struct Output {
    monitor: gdk::Monitor,
    logical: Rect,
    name: String,
}

fn resolve(rect: Rect) -> Result<(Viewport, gdk::Monitor, Rect), String> {
    let outs = outputs();
    let mut full: Vec<&Output> = outs.iter().filter(|o| o.logical.intersect(&rect) == Some(rect)).collect();
    if full.len() > 1 {
        return Err("Scrolling capture has to stay on one screen.".into());
    }
    if let Some(o) = full.pop() {
        let scale = hypr::monitors()
            .ok()
            .and_then(|ms| ms.into_iter().find(|m| m.name == o.name).map(|m| m.scale))
            .filter(|s| *s > 0.0)
            .unwrap_or(o.monitor.scale_factor() as f64);
        let viewport = Viewport { logical: rect, output: o.name.clone(), scale };
        return Ok((viewport, o.monitor.clone(), o.logical));
    }
    let partial = outs.iter().filter(|o| o.logical.intersect(&rect).is_some()).count();
    if partial >= 1 {
        Err("The selection has to sit fully on one screen.".into())
    } else {
        Err("The selection isn't on a screen.".into())
    }
}

fn outputs() -> Vec<Output> {
    let Some(display) = gdk::Display::default() else { return Vec::new() };
    let list = display.monitors();
    (0..list.n_items())
        .filter_map(|i| {
            let monitor = list.item(i)?.downcast::<gdk::Monitor>().ok()?;
            let g = monitor.geometry();
            let logical = Rect::new(g.x(), g.y(), g.width(), g.height());
            let name = monitor.connector().map(|c| c.to_string()).unwrap_or_default();
            Some(Output { monitor, logical, name })
        })
        .collect()
}

fn place_hud(output: Rect, view: Rect, cursor: (i32, i32)) -> (Rect, bool) {
    const W: i32 = 540;
    const H: i32 = 64;
    const GAP: i32 = 12;
    let clamp = |v: i32, lo: i32, hi: i32| v.max(lo).min(hi.max(lo));
    // A drag ends on a corner. Keep the bar off that point so the wheel hits the page.
    let candidates = [
        Rect::new(clamp(view.x, output.x, output.right() - W), view.y - GAP - H, W, H),
        Rect::new(view.x - GAP - W, clamp(view.y, output.y, output.bottom() - H), W, H),
        Rect::new(view.right() + GAP, clamp(view.y, output.y, output.bottom() - H), W, H),
        Rect::new(clamp(view.x, output.x, output.right() - W), view.bottom() + GAP, W, H),
    ];
    for c in candidates {
        let on_cursor = inside_pad(c, cursor.0, cursor.1, 12);
        if output.intersect(&c) == Some(c) && c.intersect(&view).is_none() && !on_cursor {
            return (c, false);
        }
    }
    let fallback = Rect::new(output.x + GAP, (output.bottom() - H - GAP).max(output.y), W.min(output.w - 2 * GAP).max(1), H);
    let overlaps = fallback.intersect(&view).is_some();
    (fallback, overlaps)
}

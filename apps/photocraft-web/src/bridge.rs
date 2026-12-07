//! The page bridge: a host page (the AgencyOS editor module, an iframe parent) drives the editor
//! over `postMessage`, the way the desktop's TCP control server does.
//!
//! The page posts `{"id": 7, "method": "ui.click", "params": {…}}` to the editor's window; the
//! editor answers `{"id": 7, "reply": {…}}` to its parent window, `reply` being the same object
//! the desktop's control channel writes as one line (`docs/control-protocol.md`). The requests run
//! through `photocraft_ui_egui::control::handle`, the method table the desktop server and the
//! tests use, so a method that exists there exists here.
//!
//! A reply settles when its request is answered, which for synthetic input is a pass or more
//! later (`Reply::AfterInput`), so replies are collected in the frame loop ([`Bridge::drain`])
//! rather than inside the listener.
//!
//! Which page may drive the editor: `?control-origin=https://app.example` names the embedding
//! page's origin; without it only the page's own origin is accepted, so a page from another
//! origin cannot edit the open design.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use photocraft_ui_egui::control::{ControlRequest, ControlResponse};
use serde_json::Value;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast as _;

/// One request the page sent, waiting for its reply.
struct Waiting {
    /// The page's own id, echoed back with the reply.
    id: f64,
    reply: Receiver<ControlResponse>,
}

/// The page's side of the control channel: the listener, and the replies still to post back.
pub struct Bridge {
    waiting: Rc<RefCell<Vec<Waiting>>>,
}

impl Bridge {
    /// Start listening for the page's requests. The returned receiver is the app's control channel
    /// (`PhotocraftApp::with_control`).
    pub fn install(ctx: &egui::Context) -> (Self, Receiver<ControlRequest>) {
        let (requests, receiver) = channel();
        let waiting: Rc<RefCell<Vec<Waiting>>> = Rc::default();
        let Some(window) = web_sys::window() else {
            log::error!("photocraft-web: no window, the page bridge is off");
            return (Self { waiting }, receiver);
        };
        let accepted = accepted_origin(&window);
        let queued = Rc::clone(&waiting);
        let wake = ctx.clone();
        let listener = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |event: web_sys::MessageEvent| {
            // Only the page that hosts the editor may drive it.
            if accepted.as_deref() != Some(event.origin().as_str()) {
                return;
            }
            let Some((id, method, params)) = request_of(&event) else { return };
            let (request, reply) = ControlRequest::new(method, params);
            if requests.send(request.with_deadline()).is_err() {
                log::error!("photocraft-web: the control channel is gone, dropping request {id}");
                return;
            }
            queued.borrow_mut().push(Waiting { id, reply });
            // The listener runs between frames: ask for one so the request runs now rather than
            // when the app next draws for its own reasons.
            wake.request_repaint();
        });
        if window.add_event_listener_with_callback("message", listener.as_ref().unchecked_ref()).is_err() {
            log::error!("photocraft-web: could not listen for the page's control requests");
        }
        // The page outlives every frame: the listener stays for as long as the module runs.
        listener.forget();
        (Self { waiting }, receiver)
    }

    /// Post the replies that arrived since the last frame. A request the channel dropped (its
    /// deadline passed while the app drew no frame) is answered with an error, so the page is
    /// never left waiting on one.
    pub fn drain(&self) {
        let Some(window) = web_sys::window() else { return };
        let mut waiting = self.waiting.borrow_mut();
        if waiting.is_empty() {
            return;
        }
        let mut keep = Vec::with_capacity(waiting.len());
        for pending in waiting.drain(..) {
            match pending.reply.try_recv() {
                Ok(reply) => post(&window, pending.id, &reply),
                Err(TryRecvError::Empty) => keep.push(pending),
                Err(TryRecvError::Disconnected) => {
                    post(&window, pending.id, &serde_json::json!({"ok": false, "error": "the editor dropped the request"}));
                }
            }
        }
        *waiting = keep;
    }
}

/// The request a page's message carries (`{"id", "method", "params"}`). Anything else is not a
/// request and is left to the page's own listeners.
fn request_of(event: &web_sys::MessageEvent) -> Option<(f64, String, Value)> {
    let text = js_sys::JSON::stringify(&event.data()).ok()?.as_string()?;
    let message: Value = serde_json::from_str(&text).ok()?;
    let method = message.get("method")?.as_str()?.to_string();
    let id = message.get("id").and_then(Value::as_f64).unwrap_or(0.0);
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    Some((id, method, params))
}

/// Answer the page: the request's id and the control reply, to the window that hosts the editor.
fn post(window: &web_sys::Window, id: f64, reply: &ControlResponse) {
    let Ok(text) = serde_json::to_string(reply) else { return };
    let Ok(reply) = js_sys::JSON::parse(&text) else { return };
    let message: JsValue = js_sys::Object::new().into();
    let _ = js_sys::Reflect::set(&message, &JsValue::from_str("id"), &JsValue::from_f64(id));
    let _ = js_sys::Reflect::set(&message, &JsValue::from_str("reply"), &reply);
    let target = window.parent().ok().flatten().unwrap_or_else(|| window.clone());
    let _ = target.post_message(&message, "*");
}

/// The origin the page's requests must come from: `?control-origin=…` when the page names one (an
/// editor served from its own origin and framed by the app), else this page's own origin.
fn accepted_origin(window: &web_sys::Window) -> Option<String> {
    let named = window.location().search().ok().and_then(|search| query_value(&search, "control-origin"));
    named.or_else(|| window.location().origin().ok())
}

/// One query parameter's value, percent-decoded (`?control-origin=https%3A%2F%2Fapp.example`).
fn query_value(search: &str, name: &str) -> Option<String> {
    let query = search.strip_prefix('?').unwrap_or(search);
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else { continue };
        if key == name {
            return Some(percent_decode(value));
        }
    }
    None
}

/// Decode `%XX` escapes and `+`; anything else is kept as it is.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|hex| u8::from_str_radix(hex, 16).ok());
                match hex {
                    Some(byte) => {
                        out.push(byte);
                        i += 3;
                    }
                    None => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

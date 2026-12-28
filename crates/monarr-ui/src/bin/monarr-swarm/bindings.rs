//! Keep event handlers only for controls still shown by the mounted console.
//! Dropping an old form must also release the input elements captured by its closures.
use super::*;

struct Handler {
    node: Element,
    event: &'static str,
    callback: Closure<dyn FnMut()>,
}

impl Drop for Handler {
    fn drop(&mut self) {
        let _ = self.node.remove_event_listener_with_callback(
            self.event,
            self.callback.as_ref().unchecked_ref(),
        );
    }
}

thread_local! {
    static HANDLERS: RefCell<Vec<Handler>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn listen(
    node: &Element,
    event: &'static str,
    listener: impl FnMut() + 'static,
) -> Result<(), JsValue> {
    let callback = Closure::<dyn FnMut()>::new(listener);
    node.add_event_listener_with_callback(event, callback.as_ref().unchecked_ref())?;
    HANDLERS.with(|owner| {
        owner.borrow_mut().push(Handler {
            node: node.clone(),
            event,
            callback,
        })
    });
    Ok(())
}

pub(super) fn release_detached() {
    // Run after the current callback has returned and new nodes have been mounted.
    spawn_local(async {
        HANDLERS.with(|owner| {
            owner
                .borrow_mut()
                .retain(|handler| handler.node.is_connected())
        });
    });
}

pub(super) fn unmount() {
    HANDLERS.with(|owner| owner.borrow_mut().clear());
}

pub(super) struct Expiry {
    handle: i32,
    _callback: Closure<dyn FnMut()>,
}

impl Expiry {
    pub(super) fn new(st: &Rc<RefCell<SwarmState>>, intent: u64, ttl: i64) -> Option<Self> {
        let weak = Rc::downgrade(st);
        let cb = Closure::<dyn FnMut()>::new(move || {
            if let Some(state) = weak.upgrade() {
                expire(&state, intent);
            }
        });
        let ms = i32::try_from(ttl.checked_mul(1000)?).ok()?;
        let handle = st
            .borrow()
            .win
            .set_timeout_with_callback_and_timeout_and_arguments_0(cb.as_ref().unchecked_ref(), ms)
            .ok()?;
        Some(Self {
            handle,
            _callback: cb,
        })
    }
}

impl Drop for Expiry {
    fn drop(&mut self) {
        if let Some(win) = web_sys::window() {
            win.clear_timeout_with_handle(self.handle);
        }
    }
}
